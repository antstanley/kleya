//! Pluggable Node readiness probes (`cloud-init`, `immediate`, `command`).

use node_core::NodeReadinessProbe;
use std::{fs, path::Path, process::Stdio, time::Duration};
use tokio::process::Command;

/// Maximum execution time for a custom `command` readiness probe (5 seconds).
pub const COMMAND_PROBE_TIMEOUT: Duration = Duration::from_secs(5);

const CHECK_SSH_SCRIPT: &str = "/usr/local/libexec/kleya-check-ssh";
const SSH_UNITS: [&str; 6] = [
    "ssh.service",
    "ssh.socket",
    "sshd.service",
    "sshd.socket",
    "sshd@kleya-check.service",
    "ssh@kleya-check.service",
];

/// Evaluate a [`NodeReadinessProbe`] and return whether the Node is ready.
pub async fn evaluate(probe: &NodeReadinessProbe) -> bool {
    match probe {
        NodeReadinessProbe::Immediate => true,
        NodeReadinessProbe::CloudInit => check_cloud_init_and_ssh().await,
        NodeReadinessProbe::Command { argv } => check_command(argv.as_slice()).await,
    }
}

/// Return `true` only when `cloud-init status` stdout reports `status: done`.
#[must_use]
pub fn parse_cloud_init_done(stdout: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(stdout) else {
        return false;
    };
    text.lines()
        .find_map(|line| line.trim().strip_prefix("status:"))
        .is_some_and(|val| val.trim() == "done")
}

/// Return `true` if a `/proc/net/tcp` or `/proc/net/tcp6` table shows a `LISTEN` (`0A`)
/// socket bound to TCP port 22 (`:0016`).
#[must_use]
pub fn has_tcp_port_22_listener(proc_net_tcp: &str) -> bool {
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

async fn check_cloud_init_and_ssh() -> bool {
    let cloud_out = tokio::time::timeout(
        COMMAND_PROBE_TIMEOUT,
        Command::new("cloud-init")
            .arg("status")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await;

    let Ok(Ok(output)) = cloud_out else {
        return false;
    };
    if !output.status.success() || !parse_cloud_init_done(&output.stdout) {
        return false;
    }

    check_ssh_disabled().await
}

async fn check_ssh_disabled() -> bool {
    if Path::new(CHECK_SSH_SCRIPT).exists() {
        return tokio::time::timeout(
            COMMAND_PROBE_TIMEOUT,
            Command::new(CHECK_SSH_SCRIPT)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .status(),
        )
        .await
        .is_ok_and(|res| res.is_ok_and(|s| s.success()));
    }

    for unit in SSH_UNITS {
        let res = tokio::time::timeout(
            COMMAND_PROBE_TIMEOUT,
            Command::new("systemctl")
                .args(["show", "-p", "LoadState", "--value", unit])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .output(),
        )
        .await;
        let Ok(Ok(out)) = res else {
            return false;
        };
        let state = std::str::from_utf8(&out.stdout).unwrap_or("").trim();
        if !out.status.success() || !matches!(state, "masked" | "not-found") {
            return false;
        }
    }

    let mut inspected_any = false;
    for table_path in ["/proc/net/tcp", "/proc/net/tcp6"] {
        if let Ok(contents) = fs::read_to_string(table_path) {
            inspected_any = true;
            if has_tcp_port_22_listener(&contents) {
                return false;
            }
        }
    }
    inspected_any
}

async fn check_command(argv: &[String]) -> bool {
    let Some((program, rest)) = argv.split_first() else {
        return false;
    };
    tokio::time::timeout(
        COMMAND_PROBE_TIMEOUT,
        Command::new(program)
            .args(rest)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .status(),
    )
    .await
    .is_ok_and(|res| res.is_ok_and(|s| s.success()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use node_core::RemoteArgv;

    #[tokio::test]
    async fn immediate_and_command_probes_work() {
        assert!(evaluate(&NodeReadinessProbe::Immediate).await);

        let ok_probe = NodeReadinessProbe::Command {
            argv: RemoteArgv::new(vec!["/bin/sh".into(), "-c".into(), "exit 0".into()]).unwrap(),
        };
        assert!(evaluate(&ok_probe).await);

        let fail_probe = NodeReadinessProbe::Command {
            argv: RemoteArgv::new(vec!["/bin/sh".into(), "-c".into(), "exit 1".into()]).unwrap(),
        };
        assert!(!evaluate(&fail_probe).await);

        let missing_probe = NodeReadinessProbe::Command {
            argv: RemoteArgv::new(vec!["/nonexistent/kleya-probe-bin".into()]).unwrap(),
        };
        assert!(!evaluate(&missing_probe).await);
    }

    #[test]
    fn cloud_init_and_proc_net_tcp_parsers_fail_closed() {
        assert!(parse_cloud_init_done(b"status: done\n"));
        assert!(!parse_cloud_init_done(b"status: running\n"));
        assert!(!parse_cloud_init_done(b"status: error\n"));
        assert!(!parse_cloud_init_done(b""));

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
