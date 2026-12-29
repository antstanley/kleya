//! What a compute provider plugin says about its backends: the ways in which it runs a Node.

use crate::{
    config_invalid, is_valid_slug,
    provider::NODE_PROVIDER_PROTOCOL,
    setup::{has_chars, repeats},
};
use kleya_core::{
    model::market::MarketKind,
    remote::{Enrollment, NodeKind},
    Error, Result,
};
use serde::{Deserialize, Serialize};
use std::{fmt, str::FromStr};

/// Most backends that one provider has.
pub const BACKENDS_MAX: usize = 8;

/// Longest reason why a backend could not be read, in characters.
pub const UNREAD_REASON_CHARS_MAX: usize = 512;

/// Name of a backend (`^[a-z][a-z0-9-]{0,31}$`), as `--backend` takes it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct BackendName(String);

impl BackendName {
    /// Construct a validated [`BackendName`].
    ///
    /// # Errors
    ///
    /// Returns [`kleya_core::Error::ConfigInvalid`] if `raw` does not match the pattern.
    pub fn new(raw: impl Into<String>) -> Result<Self> {
        let raw = raw.into();
        if !is_valid_slug(&raw) {
            return Err(config_invalid(
                "a backend name must match ^[a-z][a-z0-9-]{0,31}$",
            ));
        }
        Ok(Self(raw))
    }

    /// Borrow the name.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for BackendName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for BackendName {
    type Err = Error;

    fn from_str(raw: &str) -> Result<Self> {
        Self::new(raw)
    }
}

impl TryFrom<String> for BackendName {
    type Error = Error;

    fn try_from(raw: String) -> Result<Self> {
        Self::new(raw)
    }
}

impl From<BackendName> for String {
    fn from(name: BackendName) -> Self {
        name.0
    }
}

/// How a Node of a backend holds a Space.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SpacesSupport {
    /// It mounts the Space.
    Mount,
    /// It keeps a local copy.
    Copy,
    /// Not at all.
    None,
}

/// One backend of a provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeBackendInfo {
    /// Its name.
    pub name: BackendName,
    /// What its Nodes run on.
    pub node_kind: NodeKind,
    /// The enrollment modes that it takes (nonempty). The first is the default.
    pub enrollment_modes: Vec<Enrollment>,
    /// The markets that it takes. Empty if it has none.
    pub markets: Vec<MarketKind>,
    /// How its Nodes hold a Space.
    pub spaces: SpacesSupport,
}

impl NodeBackendInfo {
    fn validate(&self) -> Result<()> {
        if self.enrollment_modes.is_empty() || repeats(&self.enrollment_modes) {
            return Err(config_invalid(
                "a backend must have an enrollment mode, and each once",
            ));
        }
        if repeats(&self.markets) {
            return Err(config_invalid("a backend must name each market once"));
        }
        Ok(())
    }
}

/// Static advertisement returned by `describe-provider`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeProviderInfo {
    /// Validated plugin identifier (for example `"aws"`).
    pub provider: String,
    /// Protocol identifier (must equal [`NODE_PROVIDER_PROTOCOL`]).
    pub protocol: String,
    /// Plugin version string (`1..=64` chars).
    pub version: String,
    /// The backends of this plugin (`1..=`[`BACKENDS_MAX`]). One with a single kind of machine
    /// has one.
    pub backends: Vec<NodeBackendInfo>,
}

impl NodeProviderInfo {
    /// Validate provider advertisement fields.
    ///
    /// # Errors
    ///
    /// Returns [`kleya_core::Error::ConfigInvalid`] on a malformed protocol or version, or if the
    /// backends are missing, too many, invalid or not distinct.
    pub fn validate(&self) -> Result<()> {
        if !is_valid_slug(&self.provider) {
            return Err(config_invalid("invalid provider plugin name"));
        }
        if self.protocol != NODE_PROVIDER_PROTOCOL {
            return Err(config_invalid("unsupported node provider protocol"));
        }
        if self.version.is_empty() || self.version.len() > 64 {
            return Err(config_invalid("provider version must be 1..=64 chars"));
        }
        if !(1..=BACKENDS_MAX).contains(&self.backends.len()) {
            return Err(config_invalid("a provider must have 1..=8 backends"));
        }
        let names: Vec<_> = self.backends.iter().map(|b| &b.name).collect();
        if repeats(&names) {
            return Err(config_invalid("a provider must name each backend once"));
        }
        self.backends.iter().try_for_each(NodeBackendInfo::validate)
    }

    /// The backend called `name`.
    #[must_use]
    pub fn backend(&self, name: &BackendName) -> Option<&NodeBackendInfo> {
        self.backends.iter().find(|backend| backend.name == *name)
    }
}

/// A backend whose Nodes a reply leaves out, because access to it was denied.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UnreadBackend {
    /// Its name.
    pub backend: BackendName,
    /// What the provider said (`1..=`[`UNREAD_REASON_CHARS_MAX`] characters).
    pub reason: String,
}

impl UnreadBackend {
    /// Validate the length of the reason.
    ///
    /// # Errors
    ///
    /// Returns [`kleya_core::Error::ConfigInvalid`] if it is empty or too long.
    pub fn validate(&self) -> Result<()> {
        if !has_chars(&self.reason, 1, UNREAD_REASON_CHARS_MAX) {
            return Err(config_invalid("a reason must be 1..=512 chars"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn info(backends: usize) -> NodeProviderInfo {
        let backend = |n| NodeBackendInfo {
            name: BackendName::new(format!("b{n}")).unwrap(),
            node_kind: NodeKind::Container,
            enrollment_modes: vec![Enrollment::Fingerprint, Enrollment::Secret],
            markets: vec![MarketKind::Spot, MarketKind::OnDemand],
            spaces: SpacesSupport::None,
        };
        NodeProviderInfo {
            provider: "mock".into(),
            protocol: NODE_PROVIDER_PROTOCOL.into(),
            version: "1.0.0".into(),
            backends: (0..backends).map(backend).collect(),
        }
    }

    #[test]
    fn a_backend_name_is_a_slug_of_up_to_32_bytes() {
        for (length, valid) in [(0, false), (1, true), (31, true), (32, true), (33, false)] {
            let name = "a".repeat(length);
            assert_eq!(BackendName::new(&name).is_ok(), valid, "{length}");
            assert_eq!(name.parse::<BackendName>().is_ok(), valid, "{length}");
            let read = serde_json::from_value::<BackendName>(json!(name));
            assert_eq!(read.is_ok(), valid, "{length}");
        }
        for name in ["EC2", "2ec", "-a", "a_b", "a b", "a\n"] {
            assert!(BackendName::new(name).is_err(), "{name:?}");
        }
        let name = BackendName::new("a-1").unwrap();
        assert_eq!((name.as_str(), name.to_string()), ("a-1", "a-1".into()));
        assert_eq!(serde_json::to_value(&name).unwrap(), "a-1");
    }

    #[test]
    fn a_provider_has_one_to_eight_backends() {
        for (count, valid) in [(0, false), (1, true), (7, true), (8, true), (9, false)] {
            assert_eq!(info(count).validate().is_ok(), valid, "{count}");
        }
        let found = info(2);
        let name = BackendName::new("b1").unwrap();
        assert_eq!(found.backend(&name), Some(&found.backends[1]));
        assert_eq!(info(1).backend(&name), None);
    }

    #[test]
    fn a_provider_and_its_backends_repeat_nothing() {
        let refused = |change: &dyn Fn(&mut NodeProviderInfo)| {
            let mut changed = info(2);
            change(&mut changed);
            assert!(changed.validate().is_err(), "{changed:?}");
        };
        refused(&|i| i.backends[1].name = i.backends[0].name.clone());
        refused(&|i| i.backends[1].enrollment_modes.clear());
        refused(&|i| i.backends[1].enrollment_modes[0] = Enrollment::Secret);
        refused(&|i| i.backends[1].markets[0] = MarketKind::OnDemand);
        refused(&|i| i.provider = "Mock".into());
        refused(&|i| i.protocol = "node-provider/v2".into());
        refused(&|i| i.version = String::new());
        refused(&|i| i.version = "1".repeat(65));

        let mut plain = info(1);
        plain.backends[0].markets.clear();
        plain.version = "1".repeat(64);
        plain.validate().unwrap();
    }

    #[test]
    fn a_backend_has_the_shape_of_the_schema() {
        let sent = serde_json::to_value(&info(1).backends[0]).unwrap();
        let expected = json!({
            "name": "b0", "node_kind": "container", "enrollment_modes": ["fingerprint", "secret"],
            "markets": ["spot", "on-demand"], "spaces": "none",
        });
        assert_eq!(sent, expected);
        for (spaces, name) in [
            (SpacesSupport::Mount, "mount"),
            (SpacesSupport::Copy, "copy"),
        ] {
            assert_eq!(serde_json::to_value(spaces).unwrap(), name);
        }
        for (kind, name) in [
            (NodeKind::AwsEc2, "aws-ec2"),
            (NodeKind::AwsFargate, "aws-fargate"),
            (NodeKind::AwsMicrovm, "aws-microvm"),
            (NodeKind::BareMetal, "bare-metal"),
            (NodeKind::Macos, "macos"),
        ] {
            assert_eq!(serde_json::to_value(kind).unwrap(), name);
        }
        // A plugin from before the backends says something else, and is not read by mistake.
        let old = json!({
            "provider": "mock", "protocol": NODE_PROVIDER_PROTOCOL, "version": "1",
            "node_kinds": ["container"], "enrollment_modes": ["secret"],
        });
        assert!(serde_json::from_value::<NodeProviderInfo>(old).is_err());
    }

    #[test]
    fn a_reason_is_bounded_in_characters() {
        for (length, valid) in [
            (0, false),
            (1, true),
            (511, true),
            (512, true),
            (513, false),
        ] {
            let unread = UnreadBackend {
                backend: BackendName::new("b").unwrap(),
                reason: "é".repeat(length),
            };
            assert_eq!(unread.validate().is_ok(), valid, "{length}");
        }
    }
}
