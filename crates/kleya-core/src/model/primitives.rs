//! Shared validated primitives across Core, CLI, Nodes, and Spaces.

use crate::error::{Error, Result};
use crate::limits::{
    ALPN_BYTES_MAX, CAPABILITY_NAME_BYTES_MAX, HEX_DIGEST_BYTES, LIBRARY_NAME_BYTES_MAX,
    PLUGIN_NAME_BYTES_MAX, SECRET_NAME_BYTES_MAX,
};
use once_cell::sync::Lazy;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

/// Canonical ALPN for Core control, enrollment, and capability supervision.
pub const ALPN_CORE_V1: &str = "kleya/core/1";
/// Canonical ALPN for Nodes execution (`kleya-noded`).
pub const ALPN_NODE_V1: &str = "kleya/node/1";
/// Canonical ALPN for Spaces mesh (`kleya-spaced`).
pub const ALPN_SPACE_V1: &str = "kleya/space/1";

// Constant regex literals below are compile-time constant patterns verified by unit tests.
#[allow(clippy::expect_used, clippy::disallowed_methods)]
static CAPABILITY_NAME_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"^[a-z][a-z0-9-]{0,31}$").expect("static regex compiles"));

// Constant regex literal verified by `capability_and_plugin_names_enforce_bounds_and_charset`.
#[allow(clippy::expect_used, clippy::disallowed_methods)]
static PLUGIN_NAME_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"^[a-z][a-z0-9-]{0,31}$").expect("static regex compiles"));

// Constant regex literal verified by `library_name_enforces_bounds_charset_and_reservation`.
#[allow(clippy::expect_used, clippy::disallowed_methods)]
static LIBRARY_NAME_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"^[a-z][a-z0-9-]{0,31}$").expect("static regex compiles"));

// Constant regex literal verified by `secret_name_enforces_bounds_and_never_repeats_the_input`.
#[allow(clippy::expect_used, clippy::disallowed_methods)]
static SECRET_NAME_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"^[a-z][a-z0-9-]{0,31}$").expect("static regex compiles"));

/// Name that no Library, skill or MCP server can have, because Kleya uses it on a Node.
pub const LIBRARY_RESERVED_NAME: &str = "kleya-library";

// Constant regex literal verified by `alpn_name_enforces_canonical_grammar`.
#[allow(clippy::expect_used, clippy::disallowed_methods)]
static ALPN_NAME_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"^kleya/(core|node|space|cap/[a-z][a-z0-9-]{0,31})/[1-9][0-9]*$")
        .expect("static regex compiles")
});

fn invalid(reason: impl Into<String>) -> Error {
    Error::ConfigInvalid {
        reason: reason.into(),
    }
}

fn is_lower_hex_64(s: &str) -> bool {
    s.len() == HEX_DIGEST_BYTES
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn decode_hex_32(s: &str, label: &str) -> Result<[u8; 32]> {
    if !is_lower_hex_64(s) {
        return Err(invalid(format!("{label} must match ^[0-9a-f]{{64}}$")));
    }
    let mut out = [0u8; 32];
    let bytes = s.as_bytes();
    let (pairs, rem) = bytes.as_chunks::<2>();
    debug_assert_eq!(rem, &[0u8; 0][..]);
    for (slot, pair) in out.iter_mut().zip(pairs) {
        let hi = hex_nibble(pair[0])?;
        let lo = hex_nibble(pair[1])?;
        *slot = (hi << 4) | lo;
    }
    debug_assert_eq!(encode_hex_32(&out), s);
    Ok(out)
}

fn hex_nibble(b: u8) -> Result<u8> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        _ => Err(invalid("invalid lowercase hex character")),
    }
}

fn encode_hex_32(bytes: &[u8; 32]) -> String {
    const TABLE: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(HEX_DIGEST_BYTES);
    for &b in bytes {
        out.push(char::from(TABLE[usize::from(b >> 4)]));
        out.push(char::from(TABLE[usize::from(b & 0x0f)]));
    }
    debug_assert_eq!(out.len(), HEX_DIGEST_BYTES);
    out
}

/// Lowercase hexadecimal encoding of a 32-byte `BLAKE3` digest (`^[0-9a-f]{64}$`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Blake3Digest(String);

impl Blake3Digest {
    /// Validate a lowercase 64-hex `BLAKE3` digest string.
    pub fn new(raw: impl Into<String>) -> Result<Self> {
        let raw = raw.into();
        if !is_lower_hex_64(&raw) {
            return Err(invalid(
                "blake3 digest must be 64 lowercase hexadecimal characters",
            ));
        }
        assert_eq!(raw.len(), HEX_DIGEST_BYTES);
        Ok(Self(raw))
    }

    /// Encode raw 32-byte digest into a validated [`Blake3Digest`].
    #[must_use]
    pub fn from_bytes(bytes: &[u8; 32]) -> Self {
        let encoded = encode_hex_32(bytes);
        debug_assert!(is_lower_hex_64(&encoded));
        Self(encoded)
    }

    /// Decode the validated hex digest back into 32 raw bytes.
    pub fn to_bytes(&self) -> Result<[u8; 32]> {
        decode_hex_32(&self.0, "blake3 digest")
    }

    /// Borrow the lowercase hex string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Blake3Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for Blake3Digest {
    type Err = Error;
    fn from_str(s: &str) -> Result<Self> {
        Self::new(s)
    }
}

impl TryFrom<String> for Blake3Digest {
    type Error = Error;
    fn try_from(value: String) -> Result<Self> {
        Self::new(value)
    }
}

impl From<Blake3Digest> for String {
    fn from(value: Blake3Digest) -> Self {
        value.0
    }
}

/// Lowercase hexadecimal encoding of a 32-byte `iroh` `EndpointId` (`^[0-9a-f]{64}$`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct IrohEndpointId(String);

impl IrohEndpointId {
    /// Validate a lowercase 64-hex `iroh` endpoint identifier.
    pub fn new(raw: impl Into<String>) -> Result<Self> {
        let raw = raw.into();
        if !is_lower_hex_64(&raw) {
            return Err(invalid(
                "iroh endpoint id must be 64 lowercase hexadecimal characters",
            ));
        }
        assert_eq!(raw.len(), HEX_DIGEST_BYTES);
        Ok(Self(raw))
    }

    /// Encode a 32-byte Ed25519 public key into an [`IrohEndpointId`].
    #[must_use]
    pub fn from_bytes(bytes: &[u8; 32]) -> Self {
        let encoded = encode_hex_32(bytes);
        debug_assert!(is_lower_hex_64(&encoded));
        Self(encoded)
    }

    /// Decode the validated hex endpoint ID into 32 raw bytes.
    pub fn to_bytes(&self) -> Result<[u8; 32]> {
        decode_hex_32(&self.0, "iroh endpoint id")
    }

    /// Borrow the lowercase hex string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for IrohEndpointId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for IrohEndpointId {
    type Err = Error;
    fn from_str(s: &str) -> Result<Self> {
        Self::new(s)
    }
}

impl TryFrom<String> for IrohEndpointId {
    type Error = Error;
    fn try_from(value: String) -> Result<Self> {
        Self::new(value)
    }
}

impl From<IrohEndpointId> for String {
    fn from(value: IrohEndpointId) -> Self {
        value.0
    }
}

/// Validated pluggable Tier 1 capability identifier (`^[a-z][a-z0-9-]{0,31}$`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct CapabilityName(String);

impl CapabilityName {
    /// Validate a capability name such as `nodes` or `spaces`.
    pub fn new(raw: impl Into<String>) -> Result<Self> {
        let raw = raw.into();
        if raw.is_empty() || raw.len() > CAPABILITY_NAME_BYTES_MAX {
            return Err(invalid(format!(
                "capability name must be 1..={CAPABILITY_NAME_BYTES_MAX} bytes"
            )));
        }
        if !CAPABILITY_NAME_RE.is_match(&raw) {
            return Err(invalid(format!(
                "capability name '{raw}' must match ^[a-z][a-z0-9-]{{0,31}}$"
            )));
        }
        assert!(raw.len() <= CAPABILITY_NAME_BYTES_MAX);
        Ok(Self(raw))
    }

    /// Borrow the validated capability name.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for CapabilityName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for CapabilityName {
    type Err = Error;
    fn from_str(s: &str) -> Result<Self> {
        Self::new(s)
    }
}

impl TryFrom<String> for CapabilityName {
    type Error = Error;
    fn try_from(value: String) -> Result<Self> {
        Self::new(value)
    }
}

impl From<CapabilityName> for String {
    fn from(value: CapabilityName) -> Self {
        value.0
    }
}

/// Validated Tier 2 provider/auth/enrollment plugin identifier (`^[a-z][a-z0-9-]{0,31}$`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct PluginName(String);

impl PluginName {
    /// Validate a plugin name such as `aws`, `hetzner`, or `gcp`.
    pub fn new(raw: impl Into<String>) -> Result<Self> {
        let raw = raw.into();
        if raw.is_empty() || raw.len() > PLUGIN_NAME_BYTES_MAX {
            return Err(invalid(format!(
                "plugin name must be 1..={PLUGIN_NAME_BYTES_MAX} bytes"
            )));
        }
        if !PLUGIN_NAME_RE.is_match(&raw) {
            return Err(invalid(format!(
                "plugin name '{raw}' must match ^[a-z][a-z0-9-]{{0,31}}$"
            )));
        }
        assert!(raw.len() <= PLUGIN_NAME_BYTES_MAX);
        Ok(Self(raw))
    }

    /// Borrow the validated plugin name.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for PluginName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for PluginName {
    type Err = Error;
    fn from_str(s: &str) -> Result<Self> {
        Self::new(s)
    }
}

impl TryFrom<String> for PluginName {
    type Error = Error;
    fn try_from(value: String) -> Result<Self> {
        Self::new(value)
    }
}

impl From<PluginName> for String {
    fn from(value: PluginName) -> Self {
        value.0
    }
}

/// Validated name of a Library (`^[a-z][a-z0-9-]{0,31}$`, but not `kleya-library`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct LibraryName(String);

impl LibraryName {
    /// Validate the name of a Library, such as `team`.
    pub fn new(raw: impl Into<String>) -> Result<Self> {
        let raw = raw.into();
        if !LIBRARY_NAME_RE.is_match(&raw) {
            return Err(invalid(format!(
                "library name '{raw}' must match ^[a-z][a-z0-9-]{{0,31}}$"
            )));
        }
        if raw == LIBRARY_RESERVED_NAME {
            return Err(invalid(format!("the name '{raw}' is reserved")));
        }
        assert!((1..=LIBRARY_NAME_BYTES_MAX).contains(&raw.len()));
        Ok(Self(raw))
    }

    /// Borrow the validated name.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for LibraryName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for LibraryName {
    type Err = Error;
    fn from_str(s: &str) -> Result<Self> {
        Self::new(s)
    }
}

impl TryFrom<String> for LibraryName {
    type Error = Error;
    fn try_from(value: String) -> Result<Self> {
        Self::new(value)
    }
}

impl From<LibraryName> for String {
    fn from(value: LibraryName) -> Self {
        value.0
    }
}

/// Validated name of a stored secret or session preset (`^[a-z][a-z0-9-]{0,31}$`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct SecretName(String);

impl SecretName {
    /// Validate the name of a secret, such as `npm`.
    ///
    /// The error never repeats `raw`, which can be the secret itself.
    pub fn new(raw: impl Into<String>) -> Result<Self> {
        let raw = raw.into();
        if !SECRET_NAME_RE.is_match(&raw) {
            return Err(invalid(
                "the name of a secret must match ^[a-z][a-z0-9-]{0,31}$. What was given is not \
                 repeated, because it can be the secret itself",
            ));
        }
        assert!((1..=SECRET_NAME_BYTES_MAX).contains(&raw.len()));
        Ok(Self(raw))
    }

    /// Borrow the validated name.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for SecretName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for SecretName {
    type Err = Error;
    fn from_str(s: &str) -> Result<Self> {
        Self::new(s)
    }
}

impl TryFrom<String> for SecretName {
    type Error = Error;
    fn try_from(value: String) -> Result<Self> {
        Self::new(value)
    }
}

impl From<SecretName> for String {
    fn from(value: SecretName) -> Self {
        value.0
    }
}

/// Validated Kleya QUIC ALPN protocol identifier
/// (`^kleya/(core|node|space|cap/[a-z][a-z0-9-]{0,31})/[1-9][0-9]*$`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct AlpnName(String);

impl AlpnName {
    /// Validate an ALPN name such as `kleya/core/1`, `kleya/node/1`, `kleya/space/1`,
    /// or `kleya/cap/metrics/1`.
    pub fn new(raw: impl Into<String>) -> Result<Self> {
        let raw = raw.into();
        if raw.is_empty() || raw.len() > ALPN_BYTES_MAX {
            return Err(invalid(format!("alpn must be 1..={ALPN_BYTES_MAX} bytes")));
        }
        if !ALPN_NAME_RE.is_match(&raw) {
            return Err(invalid(format!(
                "alpn '{raw}' must match ^kleya/(core|node|space|cap/[a-z][a-z0-9-]{{0,31}})/[1-9][0-9]*$"
            )));
        }
        assert!(raw.len() <= ALPN_BYTES_MAX);
        Ok(Self(raw))
    }

    /// Canonical `kleya/core/1` ALPN.
    #[must_use]
    pub fn core_v1() -> Self {
        Self(ALPN_CORE_V1.to_owned())
    }

    /// Canonical `kleya/node/1` ALPN.
    #[must_use]
    pub fn node_v1() -> Self {
        Self(ALPN_NODE_V1.to_owned())
    }

    /// Canonical `kleya/space/1` ALPN.
    #[must_use]
    pub fn space_v1() -> Self {
        Self(ALPN_SPACE_V1.to_owned())
    }

    /// Borrow the ALPN string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Borrow the ALPN as raw bytes for QUIC registration.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        self.0.as_bytes()
    }
}

impl fmt::Display for AlpnName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for AlpnName {
    type Err = Error;
    fn from_str(s: &str) -> Result<Self> {
        Self::new(s)
    }
}

impl TryFrom<String> for AlpnName {
    type Error = Error;
    fn try_from(value: String) -> Result<Self> {
        Self::new(value)
    }
}

impl From<AlpnName> for String {
    fn from(value: AlpnName) -> Self {
        value.0
    }
}

/// Local Unix-socket capability bus protocol version (`>= 1`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "u32", into = "u32")]
pub struct IpcVersion(u32);

impl IpcVersion {
    /// Capability bus protocol version 1.
    pub const V1: Self = Self(1);

    /// Validate a capability bus protocol version (`>= 1`).
    pub fn new(version: u32) -> Result<Self> {
        if version == 0 {
            return Err(invalid("ipc_version must be >= 1"));
        }
        assert!(version >= 1);
        Ok(Self(version))
    }

    /// Return the underlying integer version.
    #[must_use]
    pub const fn as_u32(self) -> u32 {
        self.0
    }
}

impl fmt::Display for IpcVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl TryFrom<u32> for IpcVersion {
    type Error = Error;
    fn try_from(value: u32) -> Result<Self> {
        Self::new(value)
    }
}

impl From<IpcVersion> for u32 {
    fn from(value: IpcVersion) -> Self {
        value.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blake3_digest_and_endpoint_id_roundtrip_and_reject_invalid() {
        let bytes = [0xab; 32];
        let digest = Blake3Digest::from_bytes(&bytes);
        assert_eq!(digest.as_str(), "ab".repeat(32));
        assert_eq!(digest.to_bytes().unwrap(), bytes);

        let ep = IrohEndpointId::from_bytes(&bytes);
        assert_eq!(ep.as_str(), "ab".repeat(32));
        assert_eq!(ep.to_bytes().unwrap(), bytes);

        for bad in [
            "",
            &"a".repeat(63),
            &"a".repeat(65),
            &"A".repeat(64),
            &"g".repeat(64),
        ] {
            assert!(Blake3Digest::new(bad).is_err(), "digest accepted {bad}");
            assert!(IrohEndpointId::new(bad).is_err(), "endpoint accepted {bad}");
            let json = serde_json::to_string(bad).unwrap();
            assert!(serde_json::from_str::<Blake3Digest>(&json).is_err());
            assert!(serde_json::from_str::<IrohEndpointId>(&json).is_err());
        }
    }

    #[test]
    fn capability_and_plugin_names_enforce_bounds_and_charset() {
        for good in ["a", "nodes", "spaces", "aws", "my-cap-1", &"a".repeat(32)] {
            assert!(CapabilityName::new(good).is_ok(), "cap rejected {good}");
            assert!(PluginName::new(good).is_ok(), "plugin rejected {good}");
        }
        for bad in ["", "1abc", "-abc", "Aws", "my_cap", &"a".repeat(33)] {
            assert!(CapabilityName::new(bad).is_err(), "cap accepted {bad}");
            assert!(PluginName::new(bad).is_err(), "plugin accepted {bad}");
        }
    }

    #[test]
    fn library_name_enforces_bounds_charset_and_reservation() {
        for good in ["a", "team", "a-1-", &"a".repeat(31), &"a".repeat(32)] {
            assert_eq!(LibraryName::new(good).unwrap().as_str(), good);
        }
        let long = "a".repeat(33);
        for bad in [
            "",
            "1a",
            "-a",
            "Team",
            "a_b",
            "a/b",
            "a\n",
            "kleya-library",
            &long,
        ] {
            assert!(LibraryName::new(bad).is_err(), "library accepted {bad:?}");
            let json = serde_json::to_string(bad).unwrap();
            assert!(serde_json::from_str::<LibraryName>(&json).is_err());
        }
    }

    #[test]
    fn secret_name_enforces_bounds_and_never_repeats_the_input() {
        for good in [
            "a",
            "npm",
            "mcp-docs",
            "a-1-",
            &"a".repeat(31),
            &"a".repeat(32),
        ] {
            assert_eq!(SecretName::new(good).unwrap().as_str(), good);
        }
        let long = "a".repeat(33);
        for bad in ["", "1a", "-a", "Npm", "a_b", "a/b", "..", "a\n", &long] {
            assert!(SecretName::new(bad).is_err(), "secret accepted {bad:?}");
            let json = serde_json::to_string(bad).unwrap();
            assert!(serde_json::from_str::<SecretName>(&json).is_err());
        }
        let refused = SecretName::new("sk-Marker").unwrap_err().to_string();
        assert!(!refused.contains("Marker"), "{refused}");
    }

    #[test]
    fn alpn_name_enforces_canonical_grammar() {
        for good in [
            "kleya/core/1",
            "kleya/node/1",
            "kleya/space/1",
            "kleya/cap/metrics/1",
            "kleya/cap/custom-cap-2/12",
        ] {
            assert!(AlpnName::new(good).is_ok(), "alpn rejected {good}");
        }
        assert_eq!(AlpnName::core_v1().as_str(), ALPN_CORE_V1);
        assert_eq!(AlpnName::node_v1().as_str(), ALPN_NODE_V1);
        assert_eq!(AlpnName::space_v1().as_str(), ALPN_SPACE_V1);

        for bad in [
            "",
            "kleya/core/0",
            "kleya/remote/2",
            "kleya/cap/Bad/1",
            "kleya/cap/1bad/1",
            "other/core/1",
            "kleya/core/1/extra",
        ] {
            assert!(AlpnName::new(bad).is_err(), "alpn accepted {bad}");
        }
    }

    #[test]
    fn ipc_version_rejects_zero_and_roundtrips() {
        assert!(IpcVersion::new(0).is_err());
        assert!(serde_json::from_str::<IpcVersion>("0").is_err());
        let v1 = IpcVersion::new(1).unwrap();
        assert_eq!(v1, IpcVersion::V1);
        assert_eq!(v1.as_u32(), 1);
        let json = serde_json::to_string(&v1).unwrap();
        assert_eq!(json, "1");
        assert_eq!(serde_json::from_str::<IpcVersion>(&json).unwrap(), v1);
    }
}
