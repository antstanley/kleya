//! Embedded bootstrap script + ghostty terminfo source.

#![allow(missing_docs)]

pub const SETUP_TEMPLATE: &str = include_str!("../assets/setup_devbox.sh.j2");

pub const GHOSTTY_TERMINFO: &str = include_str!("../assets/ghostty.terminfo");

pub const SESSION_HELPER: &str = include_str!("../assets/session.py");

pub const SERVICE_GUARD: &str = include_str!("../assets/service.sh");
pub const SERVICE_INSTALL: &str = include_str!("../assets/install_service.sh");

/// Shell lines that install the sudo rule with which `kleyad` restarts capability units.
/// They expect a private directory in `$work`.
pub const RESTART_RULE_INSTALL: &str = include_str!("../assets/restart_rule.sh");

/// The version of `jj` on new Nodes and in CI on Linux.
///
/// The format of its files and its merging of operations are no stable interface, so a new version
/// comes with a run of the tests of Spaces.
pub const JJ_CLI_VERSION: &str = "0.48.0";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nodes_and_ci_install_the_same_jj() {
        let ci = include_str!("../../../.github/workflows/ci.yml");
        let on_nodes = format!(" jj-cli@{JJ_CLI_VERSION}\n");
        let in_ci = format!("cargo install jj-cli --version {JJ_CLI_VERSION} --locked --bin jj\n");
        for (file, command) in [(SETUP_TEMPLATE, on_nodes), (ci, in_ci)] {
            assert_eq!(file.matches(&command).count(), 1, "{command}");
            assert_eq!(file.matches("jj-cli").count(), 1, "another way to get jj");
        }
    }

    /// Elsewhere, the package manager of the user decides.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_jj_of_ci_is_the_tested_one() {
        if std::env::var_os("CI").is_none() {
            return;
        }
        let printed = std::process::Command::new("jj")
            .arg("--version")
            .output()
            .unwrap();
        let printed = String::from_utf8(printed.stdout).unwrap();
        // A release can print the commit after its version.
        let version = printed.trim().strip_prefix("jj ").unwrap();
        let version = version.split('-').next().unwrap();
        assert_eq!(version, JJ_CLI_VERSION);
    }

    #[test]
    fn assets_are_non_empty() {
        assert_ne!(SETUP_TEMPLATE, "");
        assert_ne!(GHOSTTY_TERMINFO, "");
        assert_ne!(RESTART_RULE_INSTALL, "");
    }
}
