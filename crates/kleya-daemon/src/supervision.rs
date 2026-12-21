//! Capability binary installation, atomic swap, 15-second registration probation
//! rollback, and independent systemd/local unit supervision hooks.

use async_trait::async_trait;
use kleya_core::{Blake3Digest, CapabilityName, Error, Result};
use kleya_ipc::{validate_revision, verify_trusted_bin_dir, RestartMode};
use kleya_net::router::BusRouter;
use std::{
    fs::{self, File},
    io::{self, Write as _},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};
use tokio::process::Command;

/// Maximum time a restarted capability has to re-register on `kleyad.sock` before rollback.
pub const CAPABILITY_REGISTRATION_PROBATION: Duration = Duration::from_secs(15);

const STAGED_CAP_PREFIX: &str = ".kleya-cap-stage-";

fn io_err(msg: impl Into<String>) -> Error {
    Error::Io(io::Error::other(msg.into()))
}

/// Binary filename for a Tier 1 capability (`kleya-noded`, `kleya-spaced`, `kleya-<cap>d`).
#[must_use]
pub fn capability_binary_name(capability: &CapabilityName) -> String {
    match capability.as_str() {
        "nodes" => "kleya-noded".to_owned(),
        "spaces" => "kleya-spaced".to_owned(),
        other => format!("kleya-{other}d"),
    }
}

/// Systemd unit name for a capability instance (`kleya-noded.service`, `kleya-spaced@<inst>.service`).
#[must_use]
pub fn capability_unit_name(capability: &CapabilityName, instance: &str) -> String {
    let bin = capability_binary_name(capability);
    if instance == "default" {
        format!("{bin}.service")
    } else {
        format!("{bin}@{instance}.service")
    }
}

/// Pluggable lifecycle controller for capability units (systemd on Linux Nodes, no-op/mock in tests).
#[async_trait]
pub trait UnitController: Send + Sync {
    /// Restart a capability unit after binary replacement.
    async fn restart(&self, capability: &CapabilityName, instance: &str) -> Result<()>;
    /// Enable and start a capability unit.
    async fn enable(&self, capability: &CapabilityName, instance: &str) -> Result<()>;
    /// Stop and disable a capability unit without deleting user data.
    async fn disable(&self, capability: &CapabilityName, instance: &str) -> Result<()>;
}

/// Linux systemd unit controller invoking `systemctl`.
#[derive(Debug, Clone, Copy)]
pub struct SystemdUnitController {
    /// Use `systemctl --user` when `true`, system `systemctl` when `false`.
    pub user_scope: bool,
}

impl SystemdUnitController {
    async fn run_systemctl(&self, action: &str, unit: &str) -> Result<()> {
        let mut cmd = Command::new("systemctl");
        cmd.env_clear().env("PATH", "/usr/bin:/bin");
        if self.user_scope {
            if let Some(xdg) = std::env::var_os("XDG_RUNTIME_DIR") {
                cmd.env("XDG_RUNTIME_DIR", xdg);
            }
            if let Some(dbus) = std::env::var_os("DBUS_SESSION_BUS_ADDRESS") {
                cmd.env("DBUS_SESSION_BUS_ADDRESS", dbus);
            }
            cmd.arg("--user");
        }
        let status = tokio::time::timeout(
            Duration::from_secs(30),
            cmd.arg(action)
                .arg("--")
                .arg(unit)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .status(),
        )
        .await
        .map_err(|_| io_err("systemctl command timed out"))??;
        if !status.success() {
            return Err(io_err(format!("systemctl {action} {unit} failed")));
        }
        Ok(())
    }
}

#[async_trait]
impl UnitController for SystemdUnitController {
    async fn restart(&self, capability: &CapabilityName, instance: &str) -> Result<()> {
        self.run_systemctl("restart", &capability_unit_name(capability, instance))
            .await
    }

    async fn enable(&self, capability: &CapabilityName, instance: &str) -> Result<()> {
        let unit = capability_unit_name(capability, instance);
        self.run_systemctl("enable", &unit).await?;
        self.run_systemctl("start", &unit).await
    }

    async fn disable(&self, capability: &CapabilityName, instance: &str) -> Result<()> {
        let unit = capability_unit_name(capability, instance);
        self.run_systemctl("stop", &unit).await?;
        self.run_systemctl("disable", &unit).await
    }
}

/// Capability installation and rollback supervisor owned by `kleyad`.
pub struct CapabilitySupervisor {
    bin_dir: PathBuf,
    units: Arc<dyn UnitController>,
    probation: Duration,
}

impl CapabilitySupervisor {
    /// Construct a supervisor managing capability binaries inside `bin_dir`.
    #[must_use]
    pub fn new(bin_dir: PathBuf, units: Arc<dyn UnitController>) -> Self {
        Self {
            bin_dir,
            units,
            probation: CAPABILITY_REGISTRATION_PROBATION,
        }
    }

    /// Override the post-restart registration probation duration (for tests).
    #[must_use]
    pub fn with_probation(mut self, probation: Duration) -> Self {
        self.probation = probation;
        self
    }

    /// Borrow the trusted binary directory.
    #[must_use]
    pub fn bin_dir(&self) -> &Path {
        &self.bin_dir
    }

    /// Verify `bin_dir` trust, digest, and revision, atomically swap `bin_dir/kleya-<cap>d`,
    /// and apply `restart_mode`:
    /// - `StageOnly`: swap on disk without killing active mount-holding units (`kleya-spaced`).
    /// - `RestartUnit`: keep `.previous`, restart unit, and roll back if the capability fails
    ///   to complete a fresh registration matching `expected_revision` on `kleyad.sock`
    ///   within `self.probation` (15 seconds).
    pub async fn install_binary(
        &self,
        capability: &CapabilityName,
        bytes: &[u8],
        expected_blake3: &Blake3Digest,
        expected_revision: &str,
        restart_mode: RestartMode,
        router: &BusRouter,
    ) -> Result<()> {
        if bytes.is_empty() {
            return Err(io_err("capability binary cannot be empty"));
        }
        validate_revision(expected_revision)?;
        verify_trusted_bin_dir(&self.bin_dir)?;

        let actual = Blake3Digest::from_bytes(blake3::hash(bytes).as_bytes());
        if &actual != expected_blake3 {
            return Err(io_err("capability binary BLAKE3 digest mismatch"));
        }

        let target = self.bin_dir.join(capability_binary_name(capability));
        let previous = beside(&target, ".previous");
        let had_previous = target.try_exists()?;

        let mut staged = tempfile::Builder::new()
            .prefix(STAGED_CAP_PREFIX)
            .tempfile_in(&self.bin_dir)?;
        staged.write_all(bytes)?;
        staged.as_file().sync_all()?;
        fs::set_permissions(staged.path(), fs::Permissions::from_mode(0o755))?;

        let prev_epoch = router
            .find_capability_with_epoch(capability, "default")
            .map_or(0, |(epoch, _)| epoch);

        if had_previous {
            let _ = fs::remove_file(&previous);
            fs::hard_link(&target, &previous)?;
        }
        staged.persist(&target).map_err(|e| e.error)?;
        File::open(&self.bin_dir)?.sync_all()?;

        if restart_mode == RestartMode::StageOnly {
            return Ok(());
        }

        if let Err(e) = self.units.restart(capability, "default").await {
            if had_previous {
                let _ = restore_previous(&target, &previous);
            }
            return Err(e);
        }

        // Wait up to probation (15s) for a fresh post-restart registration matching expected_revision.
        let deadline = tokio::time::Instant::now() + self.probation;
        while tokio::time::Instant::now() < deadline {
            if let Some((epoch, desc)) = router.find_capability_with_epoch(capability, "default") {
                if epoch > prev_epoch && desc.revision == expected_revision {
                    return Ok(());
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        // Roll back to .previous and restart it.
        if had_previous {
            let _ = restore_previous(&target, &previous);
            let _ = self.units.restart(capability, "default").await;
        }
        Err(io_err(format!(
            "capability {capability} failed to register within {}s; rolled back",
            self.probation.as_secs()
        )))
    }

    /// Enable a capability instance unit.
    pub async fn enable(&self, capability: &CapabilityName, instance: &str) -> Result<()> {
        kleya_ipc::validate_instance_id(instance)?;
        self.units.enable(capability, instance).await
    }

    /// Disable a capability instance unit.
    pub async fn disable(&self, capability: &CapabilityName, instance: &str) -> Result<()> {
        kleya_ipc::validate_instance_id(instance)?;
        self.units.disable(capability, instance).await
    }
}

fn beside(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

fn restore_previous(target: &Path, previous: &Path) -> Result<()> {
    if previous.try_exists()? {
        fs::rename(previous, target)?;
        if let Some(dir) = target.parent() {
            File::open(dir)?.sync_all()?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use kleya_net::{identity::HostIdentity, transport::bind_endpoint};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct MockUnits {
        restarts: AtomicUsize,
    }

    #[async_trait]
    impl UnitController for MockUnits {
        async fn restart(&self, _cap: &CapabilityName, _inst: &str) -> Result<()> {
            self.restarts.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        async fn enable(&self, _cap: &CapabilityName, _inst: &str) -> Result<()> {
            Ok(())
        }
        async fn disable(&self, _cap: &CapabilityName, _inst: &str) -> Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn stage_only_swaps_without_restart_and_restart_unit_rolls_back_on_timeout() -> Result<()>
    {
        let tmp = tempfile::tempdir()?;
        let bin_dir = tmp.path().join("bin");
        fs::create_dir(&bin_dir)?;
        fs::set_permissions(&bin_dir, fs::Permissions::from_mode(0o755))?;
        let units = Arc::new(MockUnits {
            restarts: AtomicUsize::new(0),
        });
        let sup = CapabilitySupervisor::new(bin_dir.clone(), units.clone())
            .with_probation(Duration::from_millis(150));

        let id = Arc::new(HostIdentity::generate_ephemeral()?);
        let ep = bind_endpoint(id.transport.clone(), vec![], true).await?;
        let router = BusRouter::new(ep, id, "rev1".into());

        // StageOnly for spaces swaps on disk with zero restarts
        let spaces_cap = CapabilityName::new("spaces")?;
        let spaced_path = bin_dir.join("kleya-spaced");
        fs::write(&spaced_path, b"old-spaced")?;
        let new_spaced = b"new-spaced";
        let digest = Blake3Digest::from_bytes(blake3::hash(new_spaced).as_bytes());
        sup.install_binary(
            &spaces_cap,
            new_spaced,
            &digest,
            "rev2",
            RestartMode::StageOnly,
            &router,
        )
        .await?;
        assert_eq!(fs::read(&spaced_path)?, new_spaced);
        assert_eq!(units.restarts.load(Ordering::SeqCst), 0);

        // RestartUnit for nodes rolls back to .previous if it fails to register within probation
        let nodes_cap = CapabilityName::new("nodes")?;
        let noded_path = bin_dir.join("kleya-noded");
        fs::write(&noded_path, b"old-noded")?;
        let new_noded = b"broken-noded";
        let ndigest = Blake3Digest::from_bytes(blake3::hash(new_noded).as_bytes());
        let err = sup
            .install_binary(
                &nodes_cap,
                new_noded,
                &ndigest,
                "rev2",
                RestartMode::RestartUnit,
                &router,
            )
            .await;
        assert!(err.is_err());
        assert_eq!(fs::read(&noded_path)?, b"old-noded");
        assert_eq!(units.restarts.load(Ordering::SeqCst), 2); // initial restart + rollback restart

        // Pre-existing registration from old epoch/revision must NOT falsely satisfy RestartUnit probation!
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        router
            .register_capability(
                kleya_ipc::CapabilityDescriptor {
                    capability: nodes_cap.clone(),
                    instance: "default".into(),
                    alpn: kleya_core::AlpnName::node_v1(),
                    route_key: None,
                    auth_policy: kleya_ipc::CapabilityAuthPolicy::PairedControllerOnly,
                    control_socket: "/tmp/kleya-noded-test.sock".into(),
                    revision: "rev1".into(),
                    ipc_version: kleya_core::IpcVersion::V1,
                },
                tx,
            )
            .map_err(|(_, m)| io_err(m))?;
        let stale_err = sup
            .install_binary(
                &nodes_cap,
                new_noded,
                &ndigest,
                "rev2",
                RestartMode::RestartUnit,
                &router,
            )
            .await;
        assert!(stale_err.is_err());
        assert_eq!(fs::read(&noded_path)?, b"old-noded");
        Ok(())
    }
}
