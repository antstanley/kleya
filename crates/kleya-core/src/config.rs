//! Provider-neutral top-level Kleya configuration across TOML, YAML, JSON, and JSONC.

use crate::error::{Error, Result};
use crate::model::primitives::{CapabilityName, LibraryName, PluginName};
use crate::sources::SessionSources;
use serde::{
    de::{Error as _, MapAccess, Visitor},
    ser::SerializeMap as _,
    Deserialize, Deserializer, Serialize, Serializer,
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

/// Settings that stand directly in `[spaces]`. Each has an underscore, which the name of a Space
/// cannot have, so a setting and the table of a Space are never confused.
pub const SPACES_SETTINGS: &[&str] = &["store_dir"];
/// Longest name of a Space in bytes, as `space-core` has it.
const SPACE_NAME_BYTES_MAX: usize = 63;

/// `[spaces]`: where the local stores of Spaces should be on this host.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SpacesCfg {
    /// Directory that has a directory for each Space, with its local store.
    pub store_dir: Option<String>,
    /// Settings for single Spaces, by the name of the Space.
    pub by_name: BTreeMap<String, SpaceStoreCfg>,
}

/// `[spaces.<name>]`: settings of this host for one Space.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SpaceStoreCfg {
    /// The same as `spaces.store_dir`, for this Space alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store_dir: Option<String>,
}

/// Whether `name` can be the name of a Space. A test in `kleya-cli` compares this with
/// `SpaceName`, which this crate does not know.
#[must_use]
pub fn is_space_name(name: &str) -> bool {
    let is_plain = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    let bytes = name.as_bytes();
    bytes.len() <= SPACE_NAME_BYTES_MAX
        && bytes.first().is_some_and(|first| is_plain(*first))
        && bytes.iter().all(|b| is_plain(*b) || *b == b'-')
}

/// Check one `store_dir`, which `key` names. Whether the directory exists is not looked at, so
/// that a disk which is not connected fails no other command.
fn check_store_dir(key: &str, dir: Option<&str>) -> Result<()> {
    let Some(dir) = dir else { return Ok(()) };
    let is_anchored = dir.starts_with('/') || dir.starts_with("~/");
    if is_anchored && !dir.chars().any(|c| c.is_ascii_control()) {
        return Ok(());
    }
    Err(Error::ConfigInvalid {
        reason: format!("{key} must begin with '/' or '~/' and have no control characters"),
    })
}

impl SpacesCfg {
    /// Whether nothing is set.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.store_dir.is_none() && self.by_name.is_empty()
    }

    /// Validate the names and every `store_dir`.
    pub fn validate(&self) -> Result<()> {
        check_store_dir("spaces.store_dir", self.store_dir.as_deref())?;
        for (name, space) in &self.by_name {
            if !is_space_name(name) {
                return Err(Error::ConfigInvalid {
                    reason: "a table in [spaces] has the name of no Space".into(),
                });
            }
            let key = format!("spaces.{name}.store_dir");
            check_store_dir(&key, space.store_dir.as_deref())?;
        }
        Ok(())
    }
}

impl Serialize for SpacesCfg {
    fn serialize<S: Serializer>(&self, to: S) -> std::result::Result<S::Ok, S::Error> {
        let len = usize::from(self.store_dir.is_some()) + self.by_name.len();
        let mut map = to.serialize_map(Some(len))?;
        // Before the tables, because TOML has no way back to the settings of the outer one.
        if let Some(dir) = &self.store_dir {
            map.serialize_entry("store_dir", dir)?;
        }
        for (name, space) in &self.by_name {
            map.serialize_entry(name, space)?;
        }
        map.end()
    }
}

/// Reads settings and tables from one map, and refuses unknown and duplicate keys.
/// `serde(flatten)` cannot be combined with `deny_unknown_fields`.
struct SpacesVisitor;

impl<'de> Visitor<'de> for SpacesVisitor {
    type Value = SpacesCfg;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("settings for Spaces, and a table for each Space that needs its own")
    }

    fn visit_map<A: MapAccess<'de>>(
        self,
        mut access: A,
    ) -> std::result::Result<Self::Value, A::Error> {
        let mut store_dir: Option<Option<String>> = None;
        let mut by_name = BTreeMap::new();
        while let Some(key) = access.next_key::<String>()? {
            let is_repeated = if key == "store_dir" {
                store_dir.replace(access.next_value()?).is_some()
            } else if is_space_name(&key) {
                by_name.insert(key, access.next_value()?).is_some()
            } else {
                return Err(A::Error::custom(
                    "neither a setting nor the name of a Space",
                ));
            };
            if is_repeated {
                return Err(A::Error::custom("duplicate key in [spaces]"));
            }
        }
        Ok(SpacesCfg {
            store_dir: store_dir.flatten(),
            by_name,
        })
    }
}

impl<'de> Deserialize<'de> for SpacesCfg {
    fn deserialize<D: Deserializer<'de>>(from: D) -> std::result::Result<Self, D::Error> {
        from.deserialize_map(SpacesVisitor)
    }
}

/// Top-level provider-neutral Kleya configuration across TOML, YAML, JSON, and JSONC.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Optional default compute provider plugin for `kleya launch` / `list` / `terminate`.
    #[serde(default)]
    pub default_provider: Option<PluginName>,
    /// Optional Library that `kleya launch` attaches without `--library` and `--no-library`.
    #[serde(default)]
    pub default_library: Option<LibraryName>,
    /// Tier 1 capability enablement and trusted `bin_dir` settings.
    #[serde(default)]
    pub capabilities: CapabilitiesCfg,
    /// Where the local stores of Spaces should be.
    #[serde(default, skip_serializing_if = "SpacesCfg::is_empty")]
    pub spaces: SpacesCfg,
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
        self.spaces.validate()?;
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
        assert!(cfg.default_library.is_none());
        assert_eq!(cfg.capabilities.enabled, vec!["nodes"]);
        assert!(!cfg.capabilities.auto_install);
        assert!(cfg.capabilities.bin_dir.is_none());
        assert!(cfg.credentials.is_empty());
        assert!(cfg.providers.is_empty());
    }

    #[test]
    fn a_setting_for_spaces_is_never_the_name_of_one() {
        for setting in SPACES_SETTINGS {
            assert!(
                setting.contains('_') && !is_space_name(setting),
                "{setting}"
            );
        }
        // Every one of them is read.
        for setting in SPACES_SETTINGS {
            let text = format!(r#"{{"spaces":{{"{setting}":"/x"}}}}"#);
            assert!(serde_json::from_str::<Config>(&text).is_ok(), "{setting}");
        }
    }

    #[test]
    fn a_store_dir_is_anchored_and_can_be_pasted_into_a_shell() {
        let checked = |dir: &str| {
            let mut cfg = Config::default();
            cfg.spaces.store_dir = Some(dir.into());
            let outer = cfg.validate();
            let mut cfg = Config::default();
            let space = SpaceStoreCfg {
                store_dir: Some(dir.into()),
            };
            cfg.spaces.by_name.insert("docs".into(), space);
            let inner = cfg.validate();
            assert_eq!(outer.is_ok(), inner.is_ok(), "{dir:?}");
            (outer, inner)
        };
        for good in ["/", "/Volumes/usb disk/k'leya", "~/", "~/stores", "/é"] {
            assert!(checked(good).0.is_ok(), "{good}");
        }
        for bad in [
            "", "~", "stores", "./x", "~user/x", "/a\0b", "/a\nb", "/a\u{7f}",
        ] {
            let (outer, inner) = checked(bad);
            assert!(outer.unwrap_err().to_string().contains("spaces.store_dir"));
            let inner = inner.unwrap_err().to_string();
            assert!(inner.contains("spaces.docs.store_dir"), "{inner}");
        }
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
