#![allow(missing_docs, clippy::unwrap_used)]

use kleya_core::Config;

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
fn jsonc_with_comments_parses() {
    let jsonc = r#"
        {
            // comment
            "default_region": "us-east-1",
            "default_profile": "default"
        }
    "#;
    let v = jsonc_parser::parse_to_serde_value::<Option<serde_json::Value>>(
        jsonc,
        &jsonc_parser::ParseOptions::default(),
    )
    .expect("jsonc")
    .expect("value");
    let c: Config = serde_json::from_value(v).expect("config");
    assert_eq!(c.default_region, "us-east-1");
}

#[test]
fn strict_forwarding() {
    let defaults = toml::from_str::<Config>("").unwrap();
    assert_eq!(
        defaults.ssh.forward,
        toml::from_str::<Config>("[ssh.forward]")
            .unwrap()
            .ssh
            .forward
    );
    let cfg: Config = toml::from_str("[[ssh.forward.path]]\nlocal='a:b'\nremote='~/a:b'").unwrap();
    assert_eq!(
        cfg.ssh.forward.path[0].mode,
        kleya_core::forward::Mode::RsyncPush
    );
    for bad in [
        "[ssh.forward]\nunknown=true",
        "[[ssh.forward.path]]\nlocal='x'\nremote='y'\nmode='pull'",
        "[[ssh.forward.port]]\ndirection='out'\nlisten='1'\nconnect='h:2'",
    ] {
        assert!(toml::from_str::<Config>(bad).is_err());
    }
}

#[test]
fn strict_session_policy() {
    let cfg = toml::from_str::<Config>("[ssh.credentials]").unwrap();
    assert_eq!(cfg, Config::default());
    assert_eq!(cfg.ssh.credentials.delivery.name(), "env-only");
    assert_eq!(cfg.ssh.credentials.names(), [] as [&str; 0]);
    for bad in ["token='secret'", "delivery='persistent'", "git='yes'"] {
        assert!(toml::from_str::<Config>(&format!("[ssh.credentials]\n{bad}")).is_err());
    }
}
