//! The check that a Node cannot be reached through SSH, a part of the `cloud-init` probe.

use super::{ended_in_time, Ended, NotReady};
use std::{fs, path::PathBuf, process::Stdio};
use tokio::process::Command;

const UNITS: [&str; 6] = [
    "ssh.service",
    "ssh.socket",
    "sshd.service",
    "sshd.socket",
    "sshd@kleya-check.service",
    "ssh@kleya-check.service",
];

/// What the check asks.
pub(super) struct SshCheck {
    /// Program of the bootstrap that does the whole check, if it is installed.
    script: PathBuf,
    /// `systemctl`, asked for the units otherwise.
    systemctl: PathBuf,
    /// Tables of the TCP sockets.
    tables: [PathBuf; 2],
}

impl Default for SshCheck {
    fn default() -> Self {
        Self {
            script: "/usr/local/libexec/kleya-check-ssh".into(),
            systemctl: "systemctl".into(),
            tables: ["/proc/net/tcp".into(), "/proc/net/tcp6".into()],
        }
    }
}

impl SshCheck {
    pub(super) async fn run(&self) -> Result<(), NotReady> {
        if self.script.exists() {
            let ended = ended_in_time(&mut Command::new(&self.script)).await;
            return match ended {
                Ended::With(0) => Ok(()),
                _ => Err(NotReady::yet("SSH is not off: kleya-check-ssh failed")),
            };
        }
        for unit in UNITS {
            self.check_unit(unit).await?;
        }
        self.check_port()
    }

    async fn check_unit(&self, unit: &str) -> Result<(), NotReady> {
        let mut show = Command::new(&self.systemctl);
        show.args(["show", "-p", "LoadState", "--value", unit])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let shown = tokio::time::timeout(super::COMMAND_PROBE_TIMEOUT, show.output()).await;
        let Some(shown) = shown
            .ok()
            .and_then(Result::ok)
            .filter(|s| s.status.success())
        else {
            let why = format!("systemctl does not show unit '{unit}'");
            return Err(unchecked(&why));
        };
        let state = std::str::from_utf8(&shown.stdout).unwrap_or("").trim();
        if matches!(state, "masked" | "not-found") {
            return Ok(());
        }
        let reason = format!("SSH is not off: unit '{unit}' is not masked");
        Err(NotReady::yet(reason))
    }

    fn check_port(&self) -> Result<(), NotReady> {
        let tables = self.tables.iter().map(fs::read_to_string);
        let readable: Vec<String> = tables.filter_map(Result::ok).collect();
        if readable.is_empty() {
            return Err(unchecked("the open ports cannot be read"));
        }
        if readable.iter().any(|table| has_tcp_port_22_listener(table)) {
            return Err(NotReady::yet("SSH is not off: port 22 accepts connections"));
        }
        Ok(())
    }
}

fn unchecked(why: &str) -> NotReady {
    NotReady::yet(format!("SSH cannot be checked: {why}"))
}

/// Return `true` if a `/proc/net/tcp` or `/proc/net/tcp6` table shows a `LISTEN` (`0A`)
/// socket bound to TCP port 22 (`:0016`).
fn has_tcp_port_22_listener(proc_net_tcp: &str) -> bool {
    proc_net_tcp.lines().skip(1).any(|line| {
        let mut cols = line.split_whitespace();
        let _slot = cols.next();
        let Some(local_addr) = cols.next() else {
            return false;
        };
        let _rem_addr = cols.next();
        let Some(state) = cols.next() else {
            return false;
        };
        state.eq_ignore_ascii_case("0A")
            && local_addr
                .rsplit_once(':')
                .is_some_and(|(_, port)| port.eq_ignore_ascii_case("0016"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    const HEADER: &str = "  sl  local_address rem_address   st\n";
    const LISTENS: &str = "   0: 00000000:0016 00000000:0000 0A\n";
    const NO_UNIT: &str = "echo not-found";

    /// A check of a temporary host whose `systemctl` is the shell script `systemctl`.
    fn host(systemctl: &str, table: &str) -> (tempfile::TempDir, SshCheck) {
        let dir = tempfile::tempdir().unwrap();
        let check = SshCheck {
            script: dir.path().join("kleya-check-ssh"),
            systemctl: dir.path().join("systemctl"),
            tables: [dir.path().join("tcp"), dir.path().join("tcp6")],
        };
        program(&check.systemctl, systemctl);
        fs::write(&check.tables[0], table).unwrap();
        (dir, check)
    }

    fn program(path: &std::path::Path, body: &str) {
        fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }

    async fn reason(check: &SshCheck) -> String {
        let refused = check.run().await.err();
        let refused = refused.unwrap_or_else(|| NotReady::yet(""));
        assert!(!refused.is_final, "{}", refused.reason);
        refused.reason
    }

    #[tokio::test]
    async fn ssh_that_is_possible_is_named() {
        let listening = format!("{HEADER}{LISTENS}");
        for (systemctl, table, expected) in [
            (NO_UNIT, HEADER, ""),
            ("echo masked", HEADER, ""),
            (
                NO_UNIT,
                listening.as_str(),
                "SSH is not off: port 22 accepts connections",
            ),
            (
                r#"[ "$5" = sshd.socket ] && echo loaded || echo masked"#,
                HEADER,
                "SSH is not off: unit 'sshd.socket' is not masked",
            ),
            (
                "exit 1",
                HEADER,
                "SSH cannot be checked: systemctl does not show unit 'ssh.service'",
            ),
        ] {
            let (_dir, check) = host(systemctl, table);
            assert_eq!(reason(&check).await, expected);
        }
    }

    #[tokio::test]
    async fn either_table_shows_a_listener_and_one_is_enough() {
        let unreadable = "SSH cannot be checked: the open ports cannot be read";
        let listens = "SSH is not off: port 22 accepts connections";
        let (_dir, check) = host(NO_UNIT, HEADER);
        fs::write(&check.tables[1], format!("{HEADER}{LISTENS}")).unwrap();
        assert_eq!(reason(&check).await, listens);
        fs::remove_file(&check.tables[0]).unwrap();
        assert_eq!(reason(&check).await, listens);
        fs::write(&check.tables[1], HEADER).unwrap();
        assert_eq!(reason(&check).await, "");
        fs::remove_file(&check.tables[1]).unwrap();
        assert_eq!(reason(&check).await, unreadable);
    }

    #[tokio::test]
    async fn the_program_of_the_bootstrap_decides_alone() {
        let failed = "SSH is not off: kleya-check-ssh failed";
        let (_dir, check) = host("exit 1", LISTENS);
        for (body, expected) in [("exit 0", ""), ("exit 1", failed), ("kill -9 $$", failed)] {
            program(&check.script, body);
            assert_eq!(reason(&check).await, expected, "{body}");
        }
    }

    #[test]
    fn proc_net_tcp_parser_finds_listeners_on_port_22() {
        let no_ssh = "\
  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 0100007F:0801 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 12345\n";
        assert!(!has_tcp_port_22_listener(no_ssh));

        let with_ssh_listen = "\
  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 00000000:0016 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 22222\n";
        assert!(has_tcp_port_22_listener(with_ssh_listen));

        // Established outbound to port 22 (`st == 01`) is not a local port-22 listener (`0A`).
        let established = "\
  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 0100007F:0016 0100007F:9999 01 00000000:00000000 00:00000000 00000000  1000        0 33333\n";
        assert!(!has_tcp_port_22_listener(established));
    }
}
