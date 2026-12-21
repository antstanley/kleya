#![allow(missing_docs, clippy::unwrap_used)]

use kleya_core::{Config, PluginName};

#[test]
fn defaults_serialize_in_all_formats_and_reparse_equal() {
    let cfg = Config::default();
    let toml_text = toml::to_string(&cfg).expect("toml");
    let yaml_text = serde_saphyr::to_string(&cfg).expect("yaml");
    let json_text = serde_json::to_string(&cfg).expect("json");

    let toml_back: Config = toml::from_str(&toml_text).expect("toml parse");
    let yaml_back: Config = serde_saphyr::from_str(&yaml_text).expect("yaml parse");
    let json_back: Config = serde_json::from_str(&json_text).expect("json parse");

    assert_eq!(cfg, toml_back);
    assert_eq!(cfg, yaml_back);
    assert_eq!(cfg, json_back);
}

#[test]
fn jsonc_with_comments_and_provider_tables_parses() {
    let jsonc = r#"
        {
            // comment
            "default_provider": "aws",
            "capabilities": {
                "enabled": ["nodes", "spaces"],
                "auto_install": false
            },
            "providers": {
                "aws": {
                    "region": "us-east-1",
                    "profile": "default"
                }
            }
        }
    "#;
    let v = jsonc_parser::parse_to_serde_value::<Option<serde_json::Value>>(
        jsonc,
        &jsonc_parser::ParseOptions::default(),
    )
    .expect("jsonc")
    .expect("value");
    let c: Config = serde_json::from_value(v).expect("config");
    let parsed = c.parse().expect("parsed");
    let aws = PluginName::new("aws").unwrap();
    assert_eq!(parsed.default_provider.as_ref(), Some(&aws));
    assert_eq!(parsed.provider_config(&aws)["region"], "us-east-1");
}

#[test]
fn strict_config_rejects_unknown_and_legacy_sections() {
    for bad in [
        "[ssh]\nuser = 'ec2-user'\n",
        "[keys]\ndir = '~/.config/kleya/keys'\n",
        "[[templates]]\nname = 'default'\n",
        "[defaults]\nmarket = 'spot'\n",
        "[bootstrap]\ninstall_ghostty_terminfo = true\n",
        "default_region = 'eu-west-1'\n",
        "provider = 'aws'\n",
        "[capabilities]\nunknown = true\n",
    ] {
        assert!(
            toml::from_str::<Config>(bad).is_err(),
            "expected rejection for legacy/unknown TOML: {bad}"
        );
    }
}
