//! The sudo rule with which `kleyad` restarts capability units on a launched Node.
//!
//! One test reads the rule. The other gives it to an account without other sudo rights and asks
//! sudo and systemd, on a disposable Linux host with systemd and passwordless sudo:
//!
//! ```text
//! cargo nextest run -p kleya-daemon --test restart_rule --run-ignored all
//! ```
#![allow(missing_docs, clippy::unwrap_used)] // The helpers of the tests unwrap as the tests do.

use kleya_bootstrap_assets::RESTART_RULE_INSTALL;
use kleya_core::CapabilityName;
use kleya_daemon::units::{capability_unit_name, restart_arguments, SYSTEMCTL};
use regex::Regex;

/// What stands in the rule between the account and the command: as root, without asking.
const AS_ROOT: &str = " ALL=(root) NOPASSWD: ";

/// The rule in the lines that install it: account, command and arguments.
fn rule() -> (&'static str, &'static str, &'static str) {
    let line = RESTART_RULE_INSTALL
        .lines()
        .find(|line| line.contains(AS_ROOT))
        .unwrap();
    let (account, right) = line.split_once(AS_ROOT).unwrap();
    let (command, arguments) = right.split_once(' ').unwrap();
    (account, command, arguments)
}

#[test]
fn documents_show_the_rule_that_is_installed() {
    let (account, command, arguments) = rule();
    let whole = format!("\n{account}{AS_ROOT}{command} {arguments}\n");
    assert!(include_str!("../../../.specs/05-bootstrap-rendering.md").contains(&whole));
    let by_hand = include_str!("../../../docs/nodes.md");
    assert!(by_hand.contains(&format!("\n  '{arguments}' >\"$rule\"\n")));
    assert!(by_hand.contains(&format!("'%s{AS_ROOT}{command} %s\\n'")));
}

/// What sudo compares: the arguments joined by spaces.
fn restart(unit: &str) -> String {
    restart_arguments(unit).join(" ")
}

const REFUSED: [&str; 32] = [
    "restart -- kleyad.service",
    "restart -- kleya-d.service",
    "restart -- kleya-noded",
    "restart -- kleya-node.service",
    "restart -- kleya-noded.socket",
    "restart -- kleya-noded.service.d",
    "restart -- kleya-nodedx.service",
    "restart -- xkleya-noded.service",
    "restart -- kleya-Noded.service",
    "restart -- kleya-1noded.service",
    "restart -- kleya-node_d.service",
    "restart -- kleya-*.service",
    "restart -- kleya-node?d.service",
    "restart -- kleya-spaced@.service",
    "restart -- kleya-spaced@-work.service",
    "restart -- kleya-spaced@my_work.service",
    "restart -- kleya-spaced@a@b.service",
    "restart -- kleya-spaced@../x.service",
    "restart -- kleya-/noded.service",
    "restart -- kleya-noded.service sshd.service",
    "restart -- sshd.service kleya-noded.service",
    "restart -- kleya-noded.service\nsshd.service",
    "restart -- kleya-noded.service ",
    "restart --  kleya-noded.service",
    "restart kleya-noded.service",
    "restart --root=/tmp -- kleya-noded.service",
    "--no-block restart -- kleya-noded.service",
    "restart",
    "try-restart -- kleya-noded.service",
    "reload-or-restart -- kleya-noded.service",
    "start -- kleya-noded.service",
    "",
];

const REFUSED_ACTIONS: [&str; 8] = [
    "stop", "enable", "disable", "mask", "reload", "edit", "kill", "link",
];

#[test]
fn rule_allows_the_restart_of_every_capability_unit_and_nothing_else() {
    let (account, command, arguments) = rule();
    assert_eq!((account, command), ("ec2-user", SYSTEMCTL));
    assert!(arguments.starts_with('^') && arguments.ends_with('$'));
    let allowed = Regex::new(arguments).unwrap();

    let long = "a".repeat(32);
    let instance = "s".repeat(63);
    for name in ["nodes", "spaces", "a", "my-cap-1", &long] {
        let capability = CapabilityName::new(name).unwrap();
        for instance in ["default", "work", "9-lives", &instance] {
            let unit = capability_unit_name(&capability, instance);
            assert!(allowed.is_match(&restart(&unit)), "{unit}");
        }
    }
    // `kleya-noded` starts a task with the same rule.
    assert!(allowed.is_match(&restart("kleya-taskd@3fa91c02.service")));
    for unit in [
        format!("kleya-{long}ad.service"),
        format!("kleya-spaced@{instance}s.service"),
    ] {
        assert!(!allowed.is_match(&restart(&unit)), "{unit}");
    }
    for arguments in REFUSED {
        assert!(!allowed.is_match(arguments), "{arguments:?}");
    }
    for action in REFUSED_ACTIONS {
        assert!(!allowed.is_match(&format!("{action} -- kleya-noded.service")));
    }
}

#[cfg(target_os = "linux")]
mod on_a_host {
    use super::*;
    use kleya_core::Result;
    use kleya_daemon::supervision::CapabilitySupervisor;
    use kleya_daemon::units::{SystemdUnitController, UnitController};
    use kleya_ipc::RestartMode;
    use kleya_net::{identity::HostIdentity, router::BusRouter, transport::bind_endpoint};
    use std::{
        fs,
        os::unix::fs::PermissionsExt as _,
        path::{Path, PathBuf},
        process::{Command, Output},
        sync::Arc,
        time::Duration,
    };

    /// Account, prefix of everything this test adds, and the capability of its units.
    const ACCOUNT: &str = "kleya-restart-test";
    const RULE_FILE: &str = "/etc/sudoers.d/90-kleya-restart-test";
    const DIR: &str = "/opt/kleya-restart-test";
    /// Tells the test binary that it runs as [`ACCOUNT`], and whether the rule is there.
    const RULE_IS: &str = "KLEYA_RESTART_TEST_RULE";
    const OLD: &[u8] = b"#!/bin/sh\nexec sleep 1000\n";

    fn sudo(args: &[&str]) -> Output {
        let run = Command::new("sudo").arg("-n").args(args).output();
        run.unwrap()
    }

    fn sudo_ok(args: &[&str]) {
        let out = sudo(args);
        let said = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{args:?}: {said}");
    }

    fn write_as_root(path: &str, text: &str) {
        let staged = tempfile::NamedTempFile::new().unwrap();
        fs::write(staged.path(), text).unwrap();
        let from = staged.path().display().to_string();
        sudo_ok(&["install", "-m", "0644", &from, path]);
    }

    /// Everything the test adds to the host. Dropping it removes all of it.
    struct Added;

    const UNITS: [&str; 5] = [
        "kleya-rtestd.service",
        "kleya-rtestd@.service",
        "kleya-rtest-offd.service",
        "kleya-rtest-brokend.service",
        "kleya-rtest-other.service",
    ];

    impl Added {
        fn new() -> Self {
            let found = Command::new("id").arg(ACCOUNT).output().unwrap();
            assert!(
                !found.status.success(),
                "{ACCOUNT} is left from an earlier run"
            );
            let added = Self;
            sudo_ok(&["useradd", "--system", "--no-create-home", ACCOUNT]);
            let bin = format!("{DIR}/bin");
            sudo_ok(&["install", "-d", "-o", ACCOUNT, "-g", ACCOUNT, DIR, &bin]);
            let unit = format!(
                "[Service]\nUser={ACCOUNT}\nExecStart={DIR}/bin/kleya-rtestd\n\
                 [Install]\nWantedBy=multi-user.target\n"
            );
            for name in UNITS {
                let broken = "[Service]\nType=oneshot\nExecStart=/bin/false\n";
                let text = if name.contains("broken") {
                    broken
                } else {
                    &unit
                };
                write_as_root(&format!("/etc/systemd/system/{name}"), text);
            }
            added
        }

        /// Install the rule as the bootstrap script of a Node does, for [`ACCOUNT`].
        fn install_rule() {
            let install = RESTART_RULE_INSTALL
                .replace("ec2-user ALL=", &format!("{ACCOUNT} ALL="))
                .replace("/etc/sudoers.d/90-kleya-restart", RULE_FILE);
            assert!(install.contains(RULE_FILE) && install.contains(ACCOUNT));
            let script = format!(
                "set -euo pipefail\nwork=$(mktemp -d)\ntrap 'rm -rf -- \"$work\"' EXIT\n{install}"
            );
            sudo_ok(&["bash", "-c", &script]);
            let rule = sudo(&["stat", "-c", "%a %U %G", RULE_FILE]);
            assert_eq!(String::from_utf8_lossy(&rule.stdout), "440 root root\n");
        }
    }

    impl Drop for Added {
        fn drop(&mut self) {
            sudo(&["rm", "-f", RULE_FILE]);
            for unit in UNITS.iter().filter(|unit| !unit.contains('@')) {
                sudo(&["systemctl", "disable", "--now", unit]);
            }
            sudo(&["systemctl", "stop", "kleya-rtestd@work.service"]);
            for unit in UNITS {
                sudo(&["rm", "-f", &format!("/etc/systemd/system/{unit}")]);
            }
            sudo(&["systemctl", "daemon-reload"]);
            sudo(&["systemctl", "reset-failed", "kleya-rtest*"]);
            sudo(&["rm", "-rf", DIR]);
            sudo(&["userdel", ACCOUNT]);
        }
    }

    /// Whether sudo would run `systemctl` with these arguments for [`ACCOUNT`]. Runs nothing.
    fn may(options: &[&str], arguments: &[&str]) -> bool {
        let as_account = ["-u", ACCOUNT, "sudo", "-n", "-l"];
        let command = [&as_account[..], options, &["--", SYSTEMCTL], arguments].concat();
        sudo(&command).status.success()
    }

    /// Run one test of this binary as [`ACCOUNT`], from a copy that it may read.
    fn as_the_account(rule: &str) {
        let copy = format!("{DIR}/{rule}");
        let me = std::env::current_exe().unwrap().display().to_string();
        sudo_ok(&["install", "-m", "0755", &me, &copy]);
        let marked = format!("{RULE_IS}={rule}");
        let test = "on_a_host::controller_as_the_account";
        let args = [
            "-u",
            ACCOUNT,
            "env",
            &marked,
            &copy,
            "--ignored",
            "--exact",
            test,
        ];
        let out = sudo(&args);
        let said = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "{said}");
        assert!(said.contains("1 passed"), "{said}");
    }

    #[test]
    #[ignore = "adds an account, a sudo rule and units to the host; needs systemd and sudo"]
    fn account_restarts_capability_units_and_nothing_else() {
        let added = Added::new();
        sudo_ok(&["systemctl", "daemon-reload"]);
        fs::write(std::env::temp_dir().join("kleya-rtestd"), OLD).unwrap();
        let old = std::env::temp_dir()
            .join("kleya-rtestd")
            .display()
            .to_string();
        let bin = format!("{DIR}/bin/kleya-rtestd");
        sudo_ok(&[
            "install", "-o", ACCOUNT, "-g", ACCOUNT, "-m", "0755", &old, &bin,
        ]);
        fs::remove_file(old).unwrap();
        sudo_ok(&["systemctl", "enable", "--now", "kleya-rtestd.service"]);

        assert!(!may(&[], &["restart", "--", "kleya-rtestd.service"]));
        as_the_account("missing");
        Added::install_rule();
        for unit in ["kleya-rtestd.service", "kleya-rtestd@work.service"] {
            assert!(may(&[], &restart_arguments(unit)), "{unit}");
            // Neither as another account or group nor in another root directory.
            assert!(!may(&["-u", "daemon"], &restart_arguments(unit)));
            assert!(!may(&["-g", "wheel"], &restart_arguments(unit)));
            assert!(!may(&["-R", "/tmp"], &restart_arguments(unit)));
        }
        // sudo judges a changed environment only when it runs the command.
        let changed = [
            "-u",
            ACCOUNT,
            "sudo",
            "-n",
            "SYSTEMD_LOG_LEVEL=debug",
            SYSTEMCTL,
        ];
        let run = sudo(&[&changed[..], &restart_arguments("kleya-rtestd.service")].concat());
        let said = String::from_utf8_lossy(&run.stderr);
        assert!(said.contains("not allowed to set"), "{said}");
        // sudo joins the arguments before it compares them. systemctl does not.
        for joined in [
            vec!["restart -- kleya-rtestd.service"],
            vec!["restart --", "kleya-rtestd.service"],
            vec!["restart", "-- kleya-rtestd.service"],
        ] {
            assert!(may(&[], &joined));
            let run = [&["-u", ACCOUNT, "sudo", "-n", SYSTEMCTL], &joined[..]].concat();
            assert!(!sudo(&run).status.success(), "{joined:?}");
        }
        for line in REFUSED.iter().filter(|line| !line.is_empty()) {
            let arguments: Vec<&str> = line.split(' ').collect();
            assert!(!may(&[], &arguments), "{line:?}");
        }
        for action in REFUSED_ACTIONS {
            assert!(
                !may(&[], &[action, "--", "kleya-rtestd.service"]),
                "{action}"
            );
        }
        as_the_account("installed");
        drop(added);
        assert!(!Path::new(DIR).exists() && !Path::new(RULE_FILE).exists());
    }

    fn capability(name: &str) -> CapabilityName {
        CapabilityName::new(name).unwrap()
    }

    /// `kleya-spaced` needs no unit but only its binary, whatever systemd allows.
    async fn enable_spaces(units: SystemdUnitController) -> Result<()> {
        let bin = PathBuf::from(DIR).join("bin");
        let binary = bin.join("kleya-spaced");
        let supervisor = CapabilitySupervisor::new(bin, Arc::new(units));
        let spaces = capability("spaces");
        assert!(supervisor.enable(&spaces, "default").await.is_err());
        fs::write(&binary, OLD)?;
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o755))?;
        supervisor.enable(&spaces, "default").await?;
        fs::remove_file(binary)?;
        Ok(())
    }

    /// Push a binary that ends at once, and return the error.
    async fn push_broken(units: SystemdUnitController) -> Result<String> {
        let bin = PathBuf::from(DIR).join("bin");
        let supervisor = CapabilitySupervisor::new(bin.clone(), Arc::new(units))
            .with_probation(Duration::from_millis(500));
        let id = Arc::new(HostIdentity::generate_ephemeral()?);
        let endpoint = bind_endpoint(id.transport.clone(), vec![], true).await?;
        let router = BusRouter::new(endpoint, id, "rev-1".into());
        let staged = tempfile::NamedTempFile::new_in(&bin)?.into_temp_path();
        fs::write(&staged, "#!/bin/sh\nexit 1\n")?;
        let mode = RestartMode::RestartUnit;
        let cap = capability("rtest");
        let pushed = supervisor
            .install_binary(&cap, staged, "rev-2", mode, &router)
            .await;
        assert_eq!(fs::read(bin.join("kleya-rtestd"))?, OLD);
        assert!(units.is_running(&cap, "default").await?);
        Ok(pushed.unwrap_err().to_string())
    }

    /// `systemctl` with no rights but those of the account, and sudo with the rule or without it.
    #[tokio::test]
    #[ignore = "run by account_restarts_capability_units_and_nothing_else"]
    async fn controller_as_the_account() -> Result<()> {
        let Ok(rule) = std::env::var(RULE_IS) else {
            return Ok(());
        };
        let units = SystemdUnitController { user_scope: false };
        let (cap, off) = (capability("rtest"), capability("rtest-off"));
        units.enable(&cap, "default").await?;
        for (refused, by_hand) in [
            (
                units.enable(&off, "default").await,
                "sudo systemctl enable --now kleya-rtest-offd",
            ),
            (
                units.disable(&cap, "default").await,
                "sudo systemctl disable --now kleya-rtestd",
            ),
        ] {
            let refused = refused.unwrap_err().to_string();
            assert!(
                refused.contains(by_hand) && refused.contains("denied"),
                "{refused}"
            );
        }
        assert!(units.is_running(&cap, "default").await?);
        for (absent, says) in [
            ("rtest-none", "no unit kleya-rtest-noned"),
            ("spaces", "<SPACE>"),
        ] {
            let refused = units.disable(&capability(absent), "default").await;
            assert!(refused.unwrap_err().to_string().contains(says), "{says}");
        }
        enable_spaces(units).await?;
        let pushed = push_broken(units).await?;
        if rule == "missing" {
            let refused = units
                .restart(&cap, "default")
                .await
                .unwrap_err()
                .to_string();
            assert!(refused.contains("sudo: "), "{refused}");
            assert!(
                pushed.contains("is running but was not restarted"),
                "{pushed}"
            );
            return Ok(());
        }
        assert_eq!(rule, "installed");
        assert!(pushed.ends_with("; rolled back"), "{pushed}");
        units.restart(&cap, "default").await?;
        units.restart(&cap, "work").await?;
        assert!(units.is_running(&cap, "work").await?);
        // The rule names no unit that exists, so a stopped one can be started with it as well.
        units.restart(&off, "default").await?;
        assert!(units.is_running(&off, "default").await?);
        let broken = units.restart(&capability("rtest-broken"), "default").await;
        let broken = broken.unwrap_err().to_string();
        assert!(
            broken.contains("Job for kleya-rtest-brokend.service failed"),
            "{broken}"
        );
        Ok(())
    }
}
