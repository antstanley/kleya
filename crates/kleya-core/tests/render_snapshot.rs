#![allow(missing_docs)]

use kleya_core::bootstrap::render::{render, render_with, BootstrapVars};

#[test]
fn renders_real_template_with_ghostty() {
    let vars = BootstrapVars::default_with(kleya_bootstrap_assets::GHOSTTY_TERMINFO);
    let out = render(&vars).expect("renders");
    insta::assert_snapshot!("setup_devbox_default", out);
}

#[test]
fn renders_real_template_without_ghostty() {
    let mut config = kleya_core::Config::default();
    config.bootstrap.install_ghostty_terminfo = false;
    let parsed = config.parse().expect("valid config");
    let vars = BootstrapVars::from_config(&parsed.bootstrap);
    assert!(!vars.install_ghostty_terminfo);
    let out = render_with(kleya_bootstrap_assets::SETUP_TEMPLATE, &vars).expect("renders");
    insta::assert_snapshot!("setup_devbox_no_ghostty", out);
}

#[test]
fn render_then_encode_rejects_oversize_extra_post_lines() {
    use kleya_core::bootstrap::encode::encode_user_data;
    use kleya_core::limits::USER_DATA_RAW_BYTES_MAX;

    let line = "echo padding padding padding padding padding".to_string();
    let extras: Vec<String> = (0..2000).map(|_| line.clone()).collect();
    let total: usize = extras.iter().map(String::len).sum();
    assert!(
        total > USER_DATA_RAW_BYTES_MAX * 4,
        "precondition: extras total = {total} must exceed 4 * RAW_MAX",
    );

    let extras_slice: &[String] = &extras;
    let vars = BootstrapVars {
        enable_credential_forwarding: false,
        install_ghostty_terminfo: false,
        ghostty_terminfo_source: "",
        install_dev_tools: false,
        node_major: 24,
        python_version: "3.12",
        extra_pre_lines: &[],
        extra_post_lines: extras_slice,
    };
    let rendered = render(&vars).expect("render");
    let err = encode_user_data(&rendered).expect_err("must reject oversize");
    assert!(
        matches!(err, kleya_core::Error::UserDataTooLarge { .. }),
        "got: {err:?}",
    );
}

#[test]
fn explicit_session_support_only() {
    let mut cfg = kleya_core::Config::default();
    for enabled in [false, true] {
        cfg.bootstrap.enable_credential_forwarding = enabled;
        let parsed = cfg.clone().parse().unwrap();
        let script = render(&BootstrapVars::from_config(&parsed.bootstrap)).unwrap();
        assert_eq!(script.contains("AcceptEnv KLEYA_SESSION"), enabled);
        assert_eq!(script.contains("/usr/local/bin/kleya-session"), enabled);
        kleya_core::bootstrap::encode::encode_user_data(&script).unwrap();
    }
}

#[test]
fn session_dependencies_are_ready_before_login_user_setup() {
    let mut vars = BootstrapVars::default_with(kleya_bootstrap_assets::GHOSTTY_TERMINFO);
    vars.enable_credential_forwarding = true;
    let script = render(&vars).unwrap();
    let (system, developer) = script
        .split_once("sudo -H -u ec2-user /bin/bash <<'KLEYA_USER_SETUP'\n")
        .expect("cloud-init must leave HOME expansion to the login user");
    let (packages, helper) = system
        .split_once("cat > /usr/local/bin/kleya-session <<'KLEYA_SESSION_HELPER'\n")
        .expect("install the session helper before developer tools");
    for package in ["rsync", "tmux"] {
        assert!(
            packages
                .lines()
                .any(|line| line.starts_with("sudo dnf install ")
                    && line.split_whitespace().any(|arg| arg == package)),
            "missing {package} before session setup"
        );
    }
    assert!(helper.starts_with(kleya_bootstrap_assets::SESSION_HELPER));
    assert!(helper.contains("sudo systemctl reload sshd"));
    assert!(developer.contains("cd \"$HOME\""));
}

#[test]
fn renders_service_with_and_without_ghostty() -> kleya_core::Result<()> {
    use kleya_core::bootstrap::service::{render_service, Release, ServiceConfig};
    use kleya_core::remote::Enrollment;
    let pin = Release {
        url: "https://example.org/kleya/v1/linux",
        sha256: &"a".repeat(64),
    };
    for enabled in [true, false] {
        let mut vars = BootstrapVars::default_with(kleya_bootstrap_assets::GHOSTTY_TERMINFO);
        vars.install_ghostty_terminfo = enabled;
        let config = ServiceConfig {
            controller: "1".repeat(64),
            nonce: "2".repeat(64),
            enrollment: Enrollment::Fingerprint,
            delivery_key: None,
        };
        let out = render_service(vars, &config, Some(&pin), Some(&pin))?;
        insta::assert_snapshot!(
            if enabled {
                "service_default"
            } else {
                "service_no_ghostty"
            },
            out
        );
    }
    Ok(())
}
