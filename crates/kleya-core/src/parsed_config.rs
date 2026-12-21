//! Typed, validated view of [`Config`] — the form commands receive after load.

use crate::config::{CapabilitiesCfg, Config, ProviderConfigMap};
use crate::error::Result;
use crate::model::primitives::{CapabilityName, PluginName};
use crate::sources::SessionSources;
use std::path::PathBuf;

/// Validated, parsed configuration view. Construct via [`Config::parse`].
#[derive(Debug, Clone)]
pub struct ParsedConfig {
    /// Optional default compute provider plugin name.
    pub default_provider: Option<PluginName>,
    /// Validated enabled Tier 1 capabilities.
    pub enabled_capabilities: Vec<CapabilityName>,
    /// Whether missing capability/provider binaries may be auto-installed.
    pub auto_install: bool,
    /// Optional configured trusted binary directory (with `~/` expanded).
    pub bin_dir: Option<PathBuf>,
    /// Raw capability configuration block.
    pub capabilities: CapabilitiesCfg,
    /// Validated operator session credential bindings.
    pub credentials: SessionSources,
    /// Opaque per-plugin configuration tables keyed by validated [`PluginName`].
    pub providers: ProviderConfigMap,
    /// Original deserialized configuration retained for `kleya config show`.
    pub raw: Config,
}

impl Config {
    /// Validate the deserialized configuration and construct a typed [`ParsedConfig`].
    pub fn parse(self) -> Result<ParsedConfig> {
        self.validate()?;
        let raw = self.clone();
        let enabled_capabilities = self
            .capabilities
            .enabled
            .iter()
            .map(CapabilityName::new)
            .collect::<Result<Vec<_>>>()?;
        let bin_dir = self.capabilities.bin_dir.as_deref().map(expand_tilde);
        Ok(ParsedConfig {
            default_provider: self.default_provider,
            enabled_capabilities,
            auto_install: self.capabilities.auto_install,
            bin_dir,
            capabilities: self.capabilities,
            credentials: self.credentials,
            providers: self.providers,
            raw,
        })
    }
}

impl ParsedConfig {
    /// Return the JSON object configured under `[providers.<name>]`, or `{}` if absent.
    #[must_use]
    pub fn provider_config(&self, provider: &PluginName) -> serde_json::Value {
        self.providers.get(provider).map_or_else(
            || serde_json::json!({}),
            |m| serde_json::Value::Object(m.clone()),
        )
    }
}

/// Expand a leading `~/` against `$HOME`. A bare `~` and unset `$HOME` are left as-is.
fn expand_tilde(p: &str) -> PathBuf {
    if let Some(rest) = p.strip_prefix("~/") {
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home).join(rest);
        }
    }
    PathBuf::from(p)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn defaults_parse_without_provider() {
        let p = Config::default().parse().unwrap();
        assert!(p.default_provider.is_none());
        assert_eq!(p.enabled_capabilities.len(), 1);
        assert_eq!(p.enabled_capabilities[0].as_str(), "nodes");
        assert!(!p.auto_install);
        assert!(p.bin_dir.is_none());
        let aws = PluginName::new("aws").unwrap();
        assert_eq!(p.provider_config(&aws), serde_json::json!({}));
    }

    #[test]
    fn bin_dir_expands_tilde() {
        let prev = std::env::var("HOME").ok();
        std::env::set_var("HOME", "/tmp/kleya-home-test");
        let mut c = Config::default();
        c.capabilities.bin_dir = Some("~/.local/bin".into());
        let p = c.parse().unwrap();
        assert_eq!(
            p.bin_dir.as_deref().map(|d| d.display().to_string()),
            Some("/tmp/kleya-home-test/.local/bin".into())
        );
        if let Some(h) = prev {
            std::env::set_var("HOME", h);
        }
    }
}
