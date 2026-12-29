use std::path::{Path, PathBuf};

use crate::bindings::read_bounded_file;
use kleya_core::limits::CONFIG_BYTES_MAX;
use kleya_core::{Config, Error, ParsedConfig, Result};
use kleya_ipc::store_place::quoted;

/// Load and parse the Kleya config from disk (or return defaults if none found).
pub fn load(explicit: Option<&str>) -> Result<ParsedConfig> {
    let path = resolved_path(explicit);
    let Some(path) = path else {
        return Config::default().parse();
    };
    let p = PathBuf::from(shellexpand::tilde(&path).to_string());
    let bytes = read_bounded_file(&p, CONFIG_BYTES_MAX)?;
    let text = String::from_utf8(bytes).map_err(|e| Error::ConfigInvalid {
        reason: format!("config not utf-8: {e}"),
    })?;
    let mut parsed = parse_by_ext(&p, &text)?.parse()?;
    parsed.file = Some(std::path::absolute(&p)?);
    Ok(parsed)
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

/// The file of `cfg` if another command only reads it with `--config`.
pub(crate) fn unusual_file(cfg: &ParsedConfig) -> Option<&Path> {
    let usual = resolved_path(None).and_then(|path| std::path::absolute(path).ok());
    cfg.file.as_deref().filter(|_| cfg.file != usual)
}

/// The configuration file in which a line can be added: `file`, or the usual one if none was read.
pub(crate) fn file_to_edit(file: Option<&Path>) -> PathBuf {
    let usual = || {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        home.unwrap_or_default().join(".config/kleya/config.toml")
    };
    file.map_or_else(usual, Path::to_path_buf)
}

/// How a message names the file in which a setting of `cfg` can be changed.
pub(crate) fn shown_file(cfg: &ParsedConfig) -> String {
    let file = quoted(&file_to_edit(cfg.file.as_deref()));
    let option = unusual_file(cfg).map_or_else(String::new, |_| {
        format!(", which other commands read only with --config {file} or KLEYA_CONFIG")
    });
    file + &option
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
                format!(r#"{{"credentials":{{"aws":{field},/*again*/"aws":{field}}}}}"#),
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

    /// The same settings in each format, with the tables in either order.
    const SPACES: [(&str, &str); 6] = [
        (
            "toml",
            "[spaces]\nstore_dir='/all'\n[spaces.docs]\nstore_dir='~/own'\n[spaces.7]\n",
        ),
        (
            "toml",
            "[spaces.7]\n[spaces.docs]\nstore_dir='~/own'\n[spaces]\nstore_dir='/all'\n",
        ),
        (
            "yaml",
            "spaces:\n  docs: {store_dir: ~/own}\n  store_dir: /all\n  '7': {}\n",
        ),
        (
            "json",
            r#"{"spaces":{"docs":{"store_dir":"~/own"},"store_dir":"/all","7":{}}}"#,
        ),
        (
            "jsonc",
            r#"{"spaces":{"store_dir":"/all",/*own*/"docs":{"store_dir":"~/own"},"7":{},}}"#,
        ),
        (
            "jsonc",
            r#"{"spaces":{"7":{},"docs":{"store_dir":"~/own"},"store_dir":"/all"}}"#,
        ),
    ];

    fn read(ext: &str, text: &str) -> Result<Config> {
        let config = parse_by_ext(&PathBuf::from(format!("test.{ext}")), text)?;
        config.validate().map(|()| config)
    }

    #[test]
    fn spaces_settings_read_the_same_in_every_format() {
        let expected = read(SPACES[3].0, SPACES[3].1).unwrap();
        assert_eq!(expected.spaces.store_dir.as_deref(), Some("/all"));
        assert_eq!(expected.spaces.by_name.len(), 2);
        let docs = &expected.spaces.by_name["docs"];
        assert_eq!(docs.store_dir.as_deref(), Some("~/own"));
        for (ext, text) in SPACES {
            let config = read(ext, text).unwrap();
            assert_eq!(config, expected, "{ext}: {text}");
            // What `config show` writes.
            let shown = toml::to_string_pretty(&config).unwrap();
            assert_eq!(read("toml", &shown).unwrap(), expected, "{shown}");
            let shown = serde_json::to_string(&config).unwrap();
            assert_eq!(read("json", &shown).unwrap(), expected, "{shown}");
        }
        let shown = toml::to_string_pretty(&Config::default()).unwrap();
        assert!(!shown.contains("spaces]"), "{shown}");
    }

    #[test]
    fn wrong_settings_for_spaces_are_refused_in_every_format() {
        let wide = |len| "a".repeat(len);
        let table = |key: &str, value: &str| {
            let json = format!(r#"{{"spaces":{{"{key}":{value}}}}}"#);
            [
                ("json", json.clone()),
                ("jsonc", json.clone()),
                ("yaml", json),
            ]
        };
        for name in [wide(63), "0".into(), "not-known-here".into()] {
            for (ext, text) in table(&name, r#"{"store_dir":"/x"}"#) {
                assert!(read(ext, &text).is_ok(), "{ext}: {text}");
            }
        }
        for (key, value) in [
            ("store_dirs", r#""/x""#),
            ("Docs", "{}"),
            ("-docs", "{}"),
            ("", "{}"),
            (&wide(64), "{}"),
            ("docs", r#""/x""#),
            ("docs", r#"{"store_dirs":"/x"}"#),
            ("docs", r#"{"store_dir":"/x","store_dir":"/y"}"#),
            ("docs", r#"{"store_dir":"x"}"#),
            ("store_dir", r#"{"store_dir":"/x"}"#),
            ("store_dir", r#""~""#),
            ("store_dir", r#""""#),
            ("store_dir", r#""/x\u0000""#),
            ("docs", r#"{},"docs":{}"#),
            ("store_dir", r#""/x","store_dir":"/x""#),
        ] {
            for (ext, text) in table(key, value) {
                assert!(read(ext, &text).is_err(), "{ext}: {text}");
            }
        }
        for text in [
            "[spaces.store_dir]\nstore_dir='/x'\n",
            "[spaces]\nstore_dir='/x'\nstore_dir='/x'\n",
            "[spaces.docs]\n[spaces.docs]\n",
            "[spaces]\ndocs='/x'\n",
            "[spaces]\nstore_dir='x'\n",
        ] {
            assert!(read("toml", text).is_err(), "{text}");
        }
    }

    #[test]
    fn names_of_spaces_are_those_of_space_core() {
        let (longest, too_long) = ("a".repeat(63), "a".repeat(64));
        for name in [
            "a",
            "0",
            "a-",
            "-a",
            "",
            "A",
            "a_b",
            "store_dir",
            "a.b",
            "é",
            &longest,
            &too_long,
        ] {
            let known = space_core::model::SpaceName::new(name).is_ok();
            assert_eq!(kleya_core::config::is_space_name(name), known, "{name}");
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
