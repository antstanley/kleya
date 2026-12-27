//! Typed, validated view of [`Config`] — the form commands receive after load.

use crate::config::{CapabilitiesCfg, Config, ProviderConfigMap, SpacesCfg};
use crate::error::{Error, Result};
use crate::model::primitives::{CapabilityName, LibraryName, PluginName};
use crate::sources::SessionSources;
use std::path::{Path, PathBuf};

/// Where the configuration wants the local store of one Space.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreDirSetting {
    /// The directory that has a directory for the Space, with `~/` expanded.
    pub dir: PathBuf,
    /// The key that says so: `spaces.store_dir` or `spaces.<name>.store_dir`.
    pub key: String,
}

/// Options of one command that replace a setting of whichever provider it uses.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProviderOverrides {
    /// Replaces `region` (`--region`).
    pub region: Option<String>,
    /// Replaces `profile` (`--profile`).
    pub profile: Option<String>,
}

/// Validated, parsed configuration view. Construct via [`Config::parse`].
#[derive(Debug, Clone)]
pub struct ParsedConfig {
    /// Optional default compute provider plugin name.
    pub default_provider: Option<PluginName>,
    /// Library that a launch attaches unless its options say otherwise.
    pub default_library: Option<LibraryName>,
    /// Validated enabled Tier 1 capabilities.
    pub enabled_capabilities: Vec<CapabilityName>,
    /// Whether missing capability/provider binaries may be auto-installed.
    pub auto_install: bool,
    /// Optional configured trusted binary directory (with `~/` expanded).
    pub bin_dir: Option<PathBuf>,
    /// Raw capability configuration block.
    pub capabilities: CapabilitiesCfg,
    /// Where the local stores of Spaces should be.
    pub spaces: SpacesCfg,
    /// The file that this was read from, for messages. `None` if there is none.
    pub file: Option<PathBuf>,
    /// Validated operator session credential bindings.
    pub credentials: SessionSources,
    /// Opaque per-plugin configuration tables keyed by validated [`PluginName`].
    pub providers: ProviderConfigMap,
    /// What the options of this command replace in every table of `providers`.
    pub provider_overrides: ProviderOverrides,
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
            default_library: self.default_library,
            enabled_capabilities,
            auto_install: self.capabilities.auto_install,
            bin_dir,
            capabilities: self.capabilities,
            spaces: self.spaces,
            file: None,
            credentials: self.credentials,
            providers: self.providers,
            provider_overrides: ProviderOverrides::default(),
            raw,
        })
    }
}

impl ParsedConfig {
    /// The setting for the local store of `space`, or `None` without one.
    pub fn store_dir_of(&self, space: &str) -> Result<Option<StoreDirSetting>> {
        let own = self.spaces.by_name.get(space);
        let own = own.and_then(|space| space.store_dir.as_deref());
        let (raw, key) = match (own, self.spaces.store_dir.as_deref()) {
            (Some(own), _) => (own, format!("spaces.{space}.store_dir")),
            (None, Some(all)) => (all, "spaces.store_dir".to_owned()),
            (None, None) => return Ok(None),
        };
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let dir = expand_store_dir(raw, home.as_deref(), &key)?;
        assert!(dir.is_absolute());
        Ok(Some(StoreDirSetting { dir, key }))
    }

    /// Return the JSON object configured under `[providers.<name>]`, or `{}` if absent.
    #[must_use]
    pub fn provider_config(&self, provider: &PluginName) -> serde_json::Value {
        self.providers.get(provider).map_or_else(
            || serde_json::json!({}),
            |m| serde_json::Value::Object(m.clone()),
        )
    }
}

/// Expand a leading `~/` of a `store_dir`. Unlike `bin_dir`, it is refused without a home
/// directory, because a store must never be begun at a place that nobody has named.
fn expand_store_dir(raw: &str, home: Option<&Path>, key: &str) -> Result<PathBuf> {
    let Some(rest) = raw.strip_prefix("~/") else {
        return Ok(PathBuf::from(raw));
    };
    let home = home.filter(|home| home.is_absolute());
    let home = home.ok_or_else(|| Error::ConfigInvalid {
        reason: format!("{key} begins with '~/', and HOME is not set to an absolute path"),
    })?;
    Ok(home.join(rest.trim_start_matches('/')))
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
    fn the_setting_of_a_space_comes_first() {
        let read = |text: &str| {
            serde_json::from_str::<Config>(text)
                .unwrap()
                .parse()
                .unwrap()
        };
        let both = read(r#"{"spaces":{"store_dir":"/all","docs":{"store_dir":"/own"},"a":{}}}"#);
        let named = |cfg: &ParsedConfig, space: &str| {
            let setting = cfg.store_dir_of(space).unwrap();
            setting.map(|it| (it.dir.display().to_string(), it.key))
        };
        let of = |dir: &str, key: &str| Some((dir.to_owned(), key.to_owned()));
        assert_eq!(named(&both, "docs"), of("/own", "spaces.docs.store_dir"));
        for other in ["a", "work", "default"] {
            assert_eq!(named(&both, other), of("/all", "spaces.store_dir"));
        }
        let one = read(r#"{"spaces":{"default":{"store_dir":"/own"}}}"#);
        assert_eq!(
            named(&one, "default"),
            of("/own", "spaces.default.store_dir")
        );
        assert_eq!(named(&one, "work"), None);
        assert_eq!(named(&read("{}"), "work"), None);
    }

    #[test]
    fn a_store_dir_below_home_needs_one() {
        let expand = |raw, home: Option<&str>| {
            expand_store_dir(raw, home.map(Path::new), "spaces.store_dir").ok()
        };
        let at = |path: &str| Some(PathBuf::from(path));
        assert_eq!(expand("~/x", Some("/home/a")), at("/home/a/x"));
        assert_eq!(expand("~//x", Some("/home/a")), at("/home/a/x"));
        assert_eq!(expand("/x", None), at("/x"));
        for home in [None, Some(""), Some("relative")] {
            assert_eq!(expand("~/x", home), None);
        }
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
