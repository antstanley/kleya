//! Pluggable Node readiness probes (`cloud-init`, `immediate`, `command`).

use node_core::NodeReadinessProbe;
use std::{fs, io::Read, path::Path, process::Stdio, time::Duration};
use tokio::process::Command;

/// Maximum execution time for a custom `command` readiness probe (5 seconds).
pub const COMMAND_PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// Status record of `cloud-init` for the current boot.
///
/// `cloud-init status` reads the same record below `/run/cloud-init`. Amazon Linux 2023 closes that
/// directory to other users than root until the first reboot, so the command fails for this daemon.
const CLOUD_INIT_STATUS_FILE: &str = "/var/lib/cloud/data/status.json";
/// Largest `cloud-init` status record that is read (64 KiB).
const CLOUD_INIT_STATUS_BYTES_MAX: u64 = 64 * 1024;
const CLOUD_INIT_FINAL_STAGE: &str = "modules-final";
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

/// Return `true` only when a `cloud-init` status record shows that its last stage has ended, no
/// stage is running and none reported an error.
#[must_use]
pub fn parse_cloud_init_done(record: &[u8]) -> bool {
    let Ok(document) = serde_json::from_slice::<serde_json::Value>(record) else {
        return false;
    };
    let Some(status) = document.get("v1").and_then(serde_json::Value::as_object) else {
        return false;
    };
    // `stage` names the running stage. A record without it is not one that we know.
    if !status.get("stage").is_some_and(serde_json::Value::is_null) {
        return false;
    }
    let stages = || status.values().filter_map(serde_json::Value::as_object);
    let failed = stages().any(|stage| {
        !stage
            .get("errors")
            .and_then(serde_json::Value::as_array)
            .is_some_and(Vec::is_empty)
    });
    let is_time = |stage: &serde_json::Map<String, serde_json::Value>, key: &str| {
        stage.get(key).is_some_and(serde_json::Value::is_number)
    };
    let unfinished = stages().any(|stage| is_time(stage, "start") && !is_time(stage, "finished"));
    let ended = status
        .get(CLOUD_INIT_FINAL_STAGE)
        .and_then(serde_json::Value::as_object)
        .is_some_and(|stage| is_time(stage, "finished"));
    ended && !failed && !unfinished
}

/// Read a `cloud-init` status record, and return `false` if it is missing, too large or not done.
fn cloud_init_done(path: &Path) -> bool {
    let Ok(file) = fs::File::open(path) else {
        return false;
    };
    let mut record = Vec::new();
    let read = file
        .take(CLOUD_INIT_STATUS_BYTES_MAX + 1)
        .read_to_end(&mut record);
    read.is_ok_and(|bytes| bytes as u64 <= CLOUD_INIT_STATUS_BYTES_MAX)
        && parse_cloud_init_done(&record)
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
    cloud_init_done(Path::new(CLOUD_INIT_STATUS_FILE)) && check_ssh_disabled().await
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

    /// Record of a first boot of Amazon Linux 2023 with cloud-init 22.2.2.
    const FIRST_BOOT_DONE: &str = r#"{ "v1": { "datasource": "DataSourceEc2",
        "init": { "errors": [], "finished": 1798293652.821751, "start": 1798293652.1804314 },
        "init-local": { "errors": [], "finished": null, "start": null },
        "modules-config": { "errors": [], "finished": 1798293653.113392, "start": 1798293653.04 },
        "modules-final": { "errors": [], "finished": 1798293771.697241, "start": 1798293653.28 },
        "modules-init": { "errors": [], "finished": null, "start": null },
        "stage": null } }"#;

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
    fn cloud_init_record_is_done_only_after_a_clean_last_stage() {
        assert!(parse_cloud_init_done(FIRST_BOOT_DONE.as_bytes()));

        for (what, from, to) in [
            (
                "a running stage",
                r#""stage": null"#,
                r#""stage": "modules-final""#,
            ),
            ("no stage field", r#""stage": null"#, r#""other": null"#),
            ("an unfinished last stage", "1798293771.697241", "null"),
            ("an unfinished earlier stage", "1798293652.821751", "null"),
            (
                "an error",
                r#""errors": [], "finished": 1798293771"#,
                r#""errors": ["x"], "finished": 1798293771"#,
            ),
            ("no last stage", "modules-final", "modules-other"),
            ("another version", r#""v1""#, r#""v2""#),
        ] {
            let record = FIRST_BOOT_DONE.replacen(from, to, 1);
            assert_ne!(record, FIRST_BOOT_DONE, "{what}: nothing was replaced");
            assert!(!parse_cloud_init_done(record.as_bytes()), "{what}");
        }
        assert!(!parse_cloud_init_done(b""));
        assert!(!parse_cloud_init_done(b"status: done\n"));
    }

    #[test]
    fn cloud_init_record_is_read_up_to_its_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("status.json");
        assert!(!cloud_init_done(&path), "a missing record");

        let limit = usize::try_from(CLOUD_INIT_STATUS_BYTES_MAX).unwrap();
        for (length, done) in [(limit - 1, true), (limit, true), (limit + 1, false)] {
            let mut record = FIRST_BOOT_DONE.as_bytes().to_vec();
            record.resize(length, b' ');
            fs::write(&path, &record).unwrap();
            assert_eq!(cloud_init_done(&path), done, "{length} bytes");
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
