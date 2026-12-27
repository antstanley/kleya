//! Units that run the capabilities of a host, and their control through systemd or through the
//! supervisor of a host without it.

mod supervised;

pub use supervised::SupervisedUnitController;

use crate::push::{failure, until, CORE_RPC_TIMEOUT};
use async_trait::async_trait;
use kleya_core::{
    limits::{UNIT_COMMAND_SECONDS_MAX, UNIT_OUTPUT_BYTES_MAX, UNIT_STATE_SECONDS_MAX},
    CapabilityName, Result,
};
use std::{future::Future, io, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::Command,
    time::Instant,
};

/// `systemctl` as the sudo rule of a launched Node names it.
pub const SYSTEMCTL: &str = "/usr/bin/systemctl";

const UNIT_COMMAND_LIMIT: Duration = Duration::from_secs(UNIT_COMMAND_SECONDS_MAX);
const UNIT_STATE_LIMIT: Duration = Duration::from_secs(UNIT_STATE_SECONDS_MAX);

const _: () = assert!(0 < UNIT_STATE_SECONDS_MAX && UNIT_STATE_SECONDS_MAX < 30);
// A controller still waits when a change of a unit has reached its limit.
const _: () =
    assert!(UNIT_STATE_SECONDS_MAX + UNIT_COMMAND_SECONDS_MAX < CORE_RPC_TIMEOUT.as_secs());
const _: () = assert!(UNIT_OUTPUT_BYTES_MAX > 0 && UNIT_OUTPUT_BYTES_MAX <= 65_536);

/// Binary filename for a Tier 1 capability (`kleya-noded`, `kleya-spaced`, `kleya-<cap>d`).
#[must_use]
pub fn capability_binary_name(capability: &CapabilityName) -> String {
    match capability.as_str() {
        "nodes" => "kleya-noded".to_owned(),
        "spaces" => "kleya-spaced".to_owned(),
        other => format!("kleya-{other}d"),
    }
}

/// Systemd unit name for a capability instance (`kleya-noded.service`,
/// `kleya-spaced@<inst>.service`).
#[must_use]
pub fn capability_unit_name(capability: &CapabilityName, instance: &str) -> String {
    let bin = capability_binary_name(capability);
    if instance == "default" {
        format!("{bin}.service")
    } else {
        format!("{bin}@{instance}.service")
    }
}

/// Arguments of [`SYSTEMCTL`] that restart `unit`. The sudo rule of a launched Node allows
/// exactly these.
#[must_use]
pub fn restart_arguments(unit: &str) -> [&str; 3] {
    ["restart", "--", unit]
}

/// Pluggable lifecycle controller for capability units (systemd on Linux Nodes, no-op/mock in
/// tests).
#[async_trait]
pub trait UnitController: Send + Sync {
    /// Restart a capability unit after binary replacement. A stopped unit is started.
    async fn restart(&self, capability: &CapabilityName, instance: &str) -> Result<()>;
    /// Whether a capability unit runs now.
    async fn is_running(&self, capability: &CapabilityName, instance: &str) -> Result<bool>;
    /// Enable and start a capability unit.
    async fn enable(&self, capability: &CapabilityName, instance: &str) -> Result<()>;
    /// Stop and disable a capability unit without deleting user data.
    async fn disable(&self, capability: &CapabilityName, instance: &str) -> Result<()>;
}

/// Linux systemd unit controller invoking `systemctl`.
///
/// In system scope it restarts units through `sudo`, unless it runs as root. It asks for no
/// other right: enabling and disabling a unit succeed only where systemd allows them to the
/// user that runs `kleyad`.
#[derive(Debug, Clone, Copy)]
pub struct SystemdUnitController {
    /// Use `systemctl --user` when `true`, system `systemctl` when `false`.
    pub user_scope: bool,
}

impl SystemdUnitController {
    fn command(self, program: &str) -> Command {
        let mut cmd = Command::new(program);
        cmd.env_clear().env("PATH", "/usr/bin:/bin");
        cmd.env("LC_ALL", "C");
        if self.user_scope {
            for name in ["XDG_RUNTIME_DIR", "DBUS_SESSION_BUS_ADDRESS"] {
                if let Some(value) = std::env::var_os(name) {
                    cmd.env(name, value);
                }
            }
            cmd.arg("--user");
        }
        cmd
    }

    async fn restart_unit(self, unit: &str) -> Result<()> {
        let as_root = !self.user_scope && !rustix::process::geteuid().is_root();
        let mut cmd = if as_root {
            let mut sudo = self.command("sudo");
            sudo.args(["-n", "--", SYSTEMCTL]);
            sudo
        } else {
            self.command("systemctl")
        };
        cmd.args(restart_arguments(unit));
        let ended = by(Instant::now() + UNIT_COMMAND_LIMIT, finished(cmd)).await;
        succeeded(ended).map_err(|cause| failure(format!("cannot restart {unit}: {cause}")))
    }

    /// Change `unit` in two steps, which share one limit, with the rights of this process alone.
    /// The error says how to do it on the host.
    async fn change(self, steps: [&str; 2], unit: &str, by_hand: &str) -> Result<()> {
        assert!(steps.contains(&by_hand));
        let deadline = Instant::now() + UNIT_COMMAND_LIMIT;
        for action in steps {
            self.step(action, unit, by_hand, deadline).await?;
        }
        Ok(())
    }

    async fn step(self, action: &str, unit: &str, by_hand: &str, deadline: Instant) -> Result<()> {
        let mut cmd = self.command("systemctl");
        cmd.args([action, "--", unit]);
        let ended = by(deadline, finished(cmd)).await;
        succeeded(ended).map_err(|cause| {
            let systemctl = if self.user_scope {
                "systemctl --user"
            } else {
                "sudo systemctl"
            };
            failure(format!(
                "cannot {action} {unit}; run on that host: {systemctl} {by_hand} --now {unit} \
                 ({cause})"
            ))
        })
    }

    /// What systemd knows of a unit, which every user may ask.
    async fn facts(self, unit: &str) -> Result<UnitFacts> {
        let mut cmd = self.command("systemctl");
        cmd.arg("show");
        cmd.args([
            "-p",
            "LoadState",
            "-p",
            "ActiveState",
            "-p",
            "UnitFileState",
        ]);
        cmd.args(["--", unit]);
        let ended = by(Instant::now() + UNIT_STATE_LIMIT, finished(cmd)).await;
        let unknown = |cause| failure(format!("cannot ask for the state of {unit}: {cause}"));
        let ended = ended.map_err(|e| unknown(e.to_string()))?;
        if !ended.success {
            return Err(unknown(ended.reason()));
        }
        Ok(UnitFacts::parse(&ended.stdout))
    }

    /// The facts of a unit that exists.
    async fn existing(self, capability: &CapabilityName, unit: &str) -> Result<UnitFacts> {
        let facts = self.facts(unit).await?;
        if facts.load != "not-found" {
            return Ok(facts);
        }
        let hint = if capability.as_str() == "spaces" {
            "; each Space has its own, kleya-spaced@<SPACE>.service"
        } else {
            ""
        };
        Err(failure(format!(
            "there is no unit {unit} on that host{hint}"
        )))
    }
}

#[async_trait]
impl UnitController for SystemdUnitController {
    async fn restart(&self, capability: &CapabilityName, instance: &str) -> Result<()> {
        self.restart_unit(&capability_unit_name(capability, instance))
            .await
    }

    async fn is_running(&self, capability: &CapabilityName, instance: &str) -> Result<bool> {
        let unit = capability_unit_name(capability, instance);
        Ok(self.facts(&unit).await?.is_running())
    }

    /// A unit that is enabled and runs needs no change, and one that is enabled and stopped needs
    /// only a restart. Neither takes more rights than an update.
    async fn enable(&self, capability: &CapabilityName, instance: &str) -> Result<()> {
        let unit = capability_unit_name(capability, instance);
        let facts = self.existing(capability, &unit).await?;
        if !facts.is_enabled() {
            return self.change(["enable", "start"], &unit, "enable").await;
        }
        if facts.is_running() {
            return Ok(());
        }
        self.restart_unit(&unit).await
    }

    async fn disable(&self, capability: &CapabilityName, instance: &str) -> Result<()> {
        let unit = capability_unit_name(capability, instance);
        self.existing(capability, &unit).await?;
        self.change(["stop", "disable"], &unit, "disable").await
    }
}

/// The part of `systemctl show` that decides what a unit needs.
#[derive(Debug, Default, PartialEq, Eq)]
struct UnitFacts {
    load: String,
    active: String,
    file: String,
}

impl UnitFacts {
    fn parse(shown: &str) -> Self {
        let mut facts = Self::default();
        for (name, value) in shown.lines().filter_map(|line| line.split_once('=')) {
            match name {
                "LoadState" => value.clone_into(&mut facts.load),
                "ActiveState" => value.clone_into(&mut facts.active),
                "UnitFileState" => value.clone_into(&mut facts.file),
                _ => {}
            }
        }
        facts
    }

    fn is_running(&self) -> bool {
        matches!(self.active.as_str(), "active" | "reloading")
    }

    /// Whether the unit starts with the host, or cannot be enabled because it has no `[Install]`.
    fn is_enabled(&self) -> bool {
        matches!(self.file.as_str(), "enabled" | "static")
    }
}

/// How a command ended, with the beginning of what it wrote.
#[derive(Debug)]
struct Ended {
    success: bool,
    stdout: String,
    stderr: String,
}

impl Ended {
    /// The first line on stderr that tells why the command failed.
    fn reason(&self) -> String {
        let mut lines = self.stderr.lines().map(str::trim);
        // sudo also warns of a host name that it cannot resolve, and goes on.
        let telling =
            |line: &&str| !line.is_empty() && !line.starts_with("sudo: unable to resolve host");
        let reason = lines.find(telling).unwrap_or("systemctl gave no reason");
        reason.to_owned()
    }
}

fn succeeded(ended: Result<Ended>) -> std::result::Result<(), String> {
    match ended {
        Ok(ended) if ended.success => Ok(()),
        Ok(ended) => Err(ended.reason()),
        Err(e) => Err(e.to_string()),
    }
}

/// Run a command to its end. One that writes more than is read of it fails on its own.
async fn finished(mut command: Command) -> io::Result<Ended> {
    let program = command.as_std().get_program().display().to_string();
    let spawned = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn();
    let mut child = spawned.map_err(|e| io::Error::other(format!("cannot run {program}: {e}")))?;
    let (stdout, stderr) = tokio::try_join!(
        beginning(child.stdout.take()),
        beginning(child.stderr.take())
    )?;
    let success = child.wait().await?.success();
    Ok(Ended {
        success,
        stdout,
        stderr,
    })
}

async fn beginning(stream: Option<impl AsyncRead + Unpin>) -> io::Result<String> {
    let mut read = Vec::new();
    if let Some(stream) = stream {
        let mut limited = stream.take(UNIT_OUTPUT_BYTES_MAX);
        limited.read_to_end(&mut read).await?;
    }
    assert!(read.len() as u64 <= UNIT_OUTPUT_BYTES_MAX);
    Ok(String::from_utf8_lossy(&read).into_owned())
}

/// Run a command that has to end before `deadline`.
async fn by<T>(deadline: Instant, run: impl Future<Output = io::Result<T>>) -> Result<T> {
    let ended = until(deadline, run).await;
    Ok(ended.ok_or_else(|| failure("systemctl command timed out"))??)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn unit_command_limits_are_exclusive() {
        for (limit, max) in [(UNIT_COMMAND_LIMIT, 30), (UNIT_STATE_LIMIT, 5)] {
            for (seconds, passes) in [(max - 1, true), (max, false), (max + 1, false)] {
                let run = async move {
                    tokio::time::sleep(Duration::from_secs(seconds)).await;
                    Ok(())
                };
                assert_eq!(
                    by(Instant::now() + limit, run).await.is_ok(),
                    passes,
                    "{seconds} s"
                );
            }
            assert_eq!(limit.as_secs(), max);
        }
    }

    fn shell(script: &str) -> Command {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", script]);
        cmd
    }

    #[tokio::test]
    async fn output_is_read_up_to_its_limit_and_a_flood_does_not_block() {
        for (extra, kept) in [(-1, 4_095), (0, 4_096), (1, 4_096)] {
            let bytes = 4_096 + extra;
            let script = format!("head -c {bytes} /dev/zero | tr '\\0' x");
            let ended = finished(shell(&script)).await.unwrap();
            assert_eq!(ended.stdout.len(), kept, "{bytes}");
        }
        let flood = finished(shell("exec cat /dev/zero >&2"));
        let ended = by(Instant::now() + UNIT_COMMAND_LIMIT, flood)
            .await
            .unwrap();
        assert!(!ended.success);
        assert_eq!(ended.stderr.len() as u64, UNIT_OUTPUT_BYTES_MAX);
    }

    #[tokio::test]
    async fn failure_names_the_first_telling_line() {
        for (script, reason) in [
            ("exit 0", None),
            ("exit 4", Some("systemctl gave no reason")),
            (
                "printf '\\nsudo: unable to resolve host box: no\\n' >&2
                 echo 'sudo: a password is required' >&2; exit 1",
                Some("sudo: a password is required"),
            ),
            (
                "echo 'Access denied\nSee system logs' >&2; exit 4",
                Some("Access denied"),
            ),
        ] {
            let ended = finished(shell(script)).await.map_err(Into::into);
            assert_eq!(succeeded(ended).err().as_deref(), reason, "{script}");
        }
        let missing = finished(Command::new("/nonexistent/systemctl")).await;
        let reason = succeeded(missing.map_err(Into::into)).unwrap_err();
        assert!(
            reason.contains("cannot run /nonexistent/systemctl"),
            "{reason}"
        );
    }

    #[test]
    fn unit_facts_decide_what_enable_has_to_do() {
        let facts = |active: &str, file: &str| {
            let shown = format!("LoadState=loaded\nActiveState={active}\nUnitFileState={file}\n");
            let facts = UnitFacts::parse(&shown);
            assert_eq!(facts.load, "loaded");
            (facts.is_running(), facts.is_enabled())
        };
        assert_eq!(facts("active", "enabled"), (true, true));
        assert_eq!(facts("reloading", "static"), (true, true));
        for active in ["inactive", "failed", "activating", "deactivating", ""] {
            assert!(!facts(active, "enabled").0, "{active}");
        }
        for file in ["disabled", "masked", "enabled-runtime", "indirect", ""] {
            assert!(!facts("active", file).1, "{file}");
        }
        assert_eq!(UnitFacts::parse("nonsense\n"), UnitFacts::default());
    }
}
