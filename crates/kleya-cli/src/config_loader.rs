use std::fs;
use std::path::{Path, PathBuf};

use kleya_core::limits::CONFIG_BYTES_MAX;
use kleya_core::{Config, Error, ParsedConfig, Result};

/// Load and parse the Kleya config from disk (or return defaults if none found).
pub fn load(explicit: Option<&str>) -> Result<ParsedConfig> {
    let path = resolved_path(explicit);
    let Some(path) = path else {
        return Config::default().parse();
    };
    let p = PathBuf::from(shellexpand::tilde(&path).to_string());
    let bytes = fs::read(&p)?;
    if bytes.len() > CONFIG_BYTES_MAX {
        return Err(Error::ConfigInvalid {
            reason: format!("config file {} bytes > {CONFIG_BYTES_MAX}", bytes.len()),
        });
    }
    let text = String::from_utf8(bytes).map_err(|e| Error::ConfigInvalid {
        reason: format!("config not utf-8: {e}"),
    })?;
    parse_by_ext(&p, &text)?.parse()
}

pub(crate) fn parse_by_ext(path: &Path, text: &str) -> Result<Config> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "toml" => toml::from_str(text).map_err(map_serde),
        "yaml" | "yml" => serde_saphyr::from_str(text).map_err(map_serde),
        "json" => serde_json::from_str(text).map_err(map_serde),
        "jsonc" => {
            let json = jsonc_parser::parse_to_serde_value::<Option<Config>>(
                text,
                &jsonc_parser::ParseOptions::default(),
            )
            .map_err(|_| Error::ConfigInvalid {
                reason: "jsonc: check syntax, field names, types and duplicate keys".into(),
            })?
            .ok_or_else(|| Error::ConfigInvalid {
                reason: "jsonc empty".into(),
            })?;
            Ok(json)
        }
        other => Err(Error::ConfigInvalid {
            reason: format!("unknown config extension: {other}"),
        }),
    }
}

fn map_serde<E>(_: E) -> Error {
    Error::ConfigInvalid {
        reason: "parse: check config syntax, field names, types and duplicate keys".into(),
    }
}

#[must_use]
pub fn resolved_path(explicit: Option<&str>) -> Option<String> {
    if let Some(p) = explicit {
        return Some(p.to_string());
    }
    let home = std::env::var("HOME").ok()?;
    for ext in ["toml", "yaml", "yml", "json", "jsonc"] {
        let p = format!("{home}/.config/kleya/config.{ext}");
        if std::path::Path::new(&p).exists() {
            return Some(p);
        }
    }
    None
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn literal_bindings_and_duplicate_keys() {
        let field = r#"{"provider":"credsd","selector":"dev","identity":"111122223333/Dev"}"#;
        let entry = r#"{provider="credsd",selector="dev",identity="111122223333/Dev"}"#;
        for (ext, one, two) in [
            (
                "toml",
                format!("[credentials]\naws={entry}"),
                format!("[credentials]\naws={entry}\naws={entry}"),
            ),
            (
                "yaml",
                format!("credentials:\n  aws: {field}"),
                format!("credentials:\n  aws: {field}\n  aws: {field}"),
            ),
            (
                "json",
                format!(r#"{{"credentials":{{"aws":{field}}}}}"#),
                format!(r#"{{"credentials":{{"aws":{field},"aws":{field}}}}}"#),
            ),
            (
                "jsonc",
                format!(r#"{{/*binding*/"credentials":{{"aws":{field},}}}}"#),
                format!(
                    r#"{{"credentials":{{"aws":{field},/*again*/"aws":{field}}}}}"#
                ),
            ),
        ] {
            let path = PathBuf::from(format!("test.{ext}"));
            let cfg = parse_by_ext(&path, &one).unwrap().parse().unwrap();
            assert_eq!(cfg.credentials["aws"].selector, "dev");
            assert!(parse_by_ext(&path, &two).is_err(), "{ext}");
            for bad in ["gh", "unknown"] {
                assert!(parse_by_ext(&path, &one.replace("credsd", bad))
                    .and_then(Config::parse)
                    .is_err());
            }
        }
    }

    #[test]
    fn providers_table_and_legacy_rejection() {
        let toml_text = r#"
default_provider = "aws"

[capabilities]
enabled = ["nodes", "spaces"]
auto_install = false

[providers.aws]
region = "eu-west-1"
instance_type = "m8g.xlarge"
"#;
        let cfg = parse_by_ext(Path::new("config.toml"), toml_text)
            .unwrap()
            .parse()
            .unwrap();
        let aws = kleya_core::PluginName::new("aws").unwrap();
        assert_eq!(cfg.default_provider.as_ref(), Some(&aws));
        assert_eq!(cfg.provider_config(&aws)["region"], "eu-west-1");
        assert!(parse_by_ext(Path::new("legacy.toml"), "[ssh]\nuser = 'ec2-user'\n").is_err());
    }
}
