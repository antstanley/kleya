//! Provider-neutral top-level Kleya configuration across TOML, YAML, JSON, and JSONC.

use crate::error::{Error, Result};
use crate::model::primitives::{CapabilityName, PluginName};
use crate::sources::SessionSources;
use serde::{
    de::{MapAccess, Visitor},
    Deserialize, Deserializer, Serialize,
};
use std::collections::BTreeMap;
use std::fmt;

/// Provider-specific configuration map forwarded verbatim to `kleya-node-<provider>`.
pub type ProviderConfigMap = BTreeMap<PluginName, serde_json::Map<String, serde_json::Value>>;

/// Refuse duplicate provider keys even across dynamic map formats (TOML/YAML/JSON/JSONC).
fn unique_provider_map<'de, D: Deserializer<'de>>(
    d: D,
) -> std::result::Result<ProviderConfigMap, D::Error> {
    struct UniqueProviders;

    impl<'de> Visitor<'de> for UniqueProviders {
        type Value = ProviderConfigMap;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a map of unique plugin names to provider configuration objects")
        }

        fn visit_map<A: MapAccess<'de>>(
            self,
            mut access: A,
        ) -> std::result::Result<Self::Value, A::Error> {
            let mut result = BTreeMap::new();
            while let Some((raw_key, value)) =
                access.next_entry::<String, serde_json::Map<String, serde_json::Value>>()?
            {
                let key = PluginName::new(raw_key).map_err(serde::de::Error::custom)?;
                if result.insert(key, value).is_some() {
                    return Err(serde::de::Error::custom("duplicate provider key"));
                }
            }
            Ok(result)
        }
    }

    d.deserialize_map(UniqueProviders)
}

/// Top-level provider-neutral Kleya configuration across TOML, YAML, JSON, and JSONC.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Optional default compute provider plugin for `kleya launch` / `list` / `terminate`.
    #[serde(default)]
    pub default_provider: Option<PluginName>,
    /// Tier 1 capability enablement and trusted `bin_dir` settings.
    #[serde(default)]
    pub capabilities: CapabilitiesCfg,
    /// Public operator session credential bindings (`SessionSources`).
    #[serde(default, deserialize_with = "crate::sources::unique_map")]
    pub credentials: SessionSources,
    /// Opaque per-plugin configuration tables validated strictly by each `kleya-node-<name>`.
    #[serde(default, deserialize_with = "unique_provider_map")]
    pub providers: ProviderConfigMap,
}

/// Tier 1 capability enablement and trusted binary directory configuration.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CapabilitiesCfg {
    /// Default Tier 1 capabilities enabled on newly provisioned cloud Nodes.
    #[serde(default = "default_enabled_capabilities")]
    pub enabled: Vec<String>,
    /// Whether missing capability or provider binaries may be downloaded automatically.
    #[serde(default)]
    pub auto_install: bool,
    /// Trusted directory for `kleyad`, `kleya-<cap>d`, `kleya-node-<p>`, and `kleya-auth-<p>`.
    #[serde(default)]
    pub bin_dir: Option<String>,
}

fn default_enabled_capabilities() -> Vec<String> {
    vec!["nodes".into()]
}

impl Default for CapabilitiesCfg {
    fn default() -> Self {
        Self {
            enabled: default_enabled_capabilities(),
            auto_install: false,
            bin_dir: None,
        }
    }
}

impl CapabilitiesCfg {
    /// Validate capability names and optional trusted binary directory.
    pub fn validate(&self) -> Result<()> {
        for cap in &self.enabled {
            CapabilityName::new(cap)?;
        }
        if let Some(dir) = &self.bin_dir {
            if dir.is_empty() || dir.contains('\0') {
                return Err(Error::ConfigInvalid {
                    reason: "capabilities.bin_dir must be a non-empty NUL-free path".into(),
                });
            }
        }
        Ok(())
    }
}

impl Config {
    /// Validate all provider-neutral configuration invariants.
    pub fn validate(&self) -> Result<()> {
        self.capabilities.validate()?;
        crate::sources::validate(&self.credentials)?;
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn defaults_validate() {
        let cfg = Config::default();
        cfg.validate().unwrap();
        assert!(cfg.default_provider.is_none());
        assert_eq!(cfg.capabilities.enabled, vec!["nodes"]);
        assert!(!cfg.capabilities.auto_install);
        assert!(cfg.capabilities.bin_dir.is_none());
        assert!(cfg.credentials.is_empty());
        assert!(cfg.providers.is_empty());
    }

    #[test]
    fn rejects_legacy_top_level_fields() {
        for bad in [
            r#"{"provider":"aws"}"#,
            r#"{"default_region":"eu-west-1"}"#,
            r#"{"ssh":{}}"#,
            r#"{"keys":{}}"#,
            r#"{"templates":[]}"#,
            r#"{"defaults":{}}"#,
            r#"{"bootstrap":{}}"#,
        ] {
            assert!(
                serde_json::from_str::<Config>(bad).is_err(),
                "expected legacy config rejection for {bad}"
            );
        }
    }

    #[test]
    fn accepts_opaque_provider_tables_and_rejects_bad_plugin_names() {
        let valid: Config = serde_json::from_str(
            r#"{
                "default_provider": "aws",
                "capabilities": {"enabled": ["nodes", "spaces"], "auto_install": false, "bin_dir": "~/.local/bin"},
                "providers": {
                    "aws": {"region": "eu-west-1", "instance_type": "m8g.xlarge"},
                    "hetzner": {"location": "fsn1"}
                }
            }"#,
        )
        .unwrap();
        valid.validate().unwrap();
        assert_eq!(
            valid.default_provider.as_ref().map(PluginName::as_str),
            Some("aws")
        );
        assert_eq!(valid.providers.len(), 2);

        assert!(serde_json::from_str::<Config>(r#"{"default_provider": "BAD_NAME"}"#).is_err());
        assert!(serde_json::from_str::<Config>(r#"{"providers": {"BAD": {}}}"#).is_err());
        assert!(
            serde_json::from_str::<Config>(r#"{"providers": {"aws": {}, "aws": {}}}"#).is_err()
        );
    }
}
