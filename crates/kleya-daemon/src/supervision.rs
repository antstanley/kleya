//! Capability binary installation, atomic swap, 15-second registration probation
//! rollback, and independent systemd/local unit supervision hooks.

use crate::push::{failure, flush_renamed, within};
use async_trait::async_trait;
use kleya_core::{
    limits::{
        BINARY_PUSH_ACCEPT_SECONDS_MAX, BINARY_PUSH_BODY_SECONDS_MAX,
        BINARY_PUSH_EXCHANGE_SECONDS_MAX, UNIT_COMMAND_SECONDS_MAX,
    },
    CapabilityName, Result,
};
use kleya_ipc::{validate_revision, verify_trusted_bin_dir, RestartMode};
use kleya_net::router::BusRouter;
use std::{
    fs,
    future::Future,
    io,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{ExitStatus, Stdio},
    sync::Arc,
    time::Duration,
};
use tempfile::TempPath;
use tokio::{
    process::Command,
    sync::{Semaphore, SemaphorePermit},
};

/// Maximum time a restarted capability has to re-register on `kleyad.sock` before rollback.
pub const CAPABILITY_REGISTRATION_PROBATION: Duration = Duration::from_secs(15);

const UNIT_COMMAND_LIMIT: Duration = Duration::from_secs(UNIT_COMMAND_SECONDS_MAX);

// A controller waits longer than an installation can take: the body, the restart of the unit,
// the registration probation, and the restart of the previous binary.
const _: () = assert!(
    BINARY_PUSH_EXCHANGE_SECONDS_MAX
        > BINARY_PUSH_ACCEPT_SECONDS_MAX
            + BINARY_PUSH_BODY_SECONDS_MAX
            + 2 * UNIT_COMMAND_SECONDS_MAX
            + CAPABILITY_REGISTRATION_PROBATION.as_secs()
);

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
        let run = cmd
            .arg(action)
            .arg("--")
            .arg(unit)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .status();
        if !unit_command(run).await?.success() {
            return Err(failure(format!("systemctl {action} {unit} failed")));
        }
        Ok(())
    }
}

async fn unit_command(run: impl Future<Output = io::Result<ExitStatus>>) -> Result<ExitStatus> {
    let ended = within(UNIT_COMMAND_LIMIT, run).await;
    Ok(ended.ok_or_else(|| failure("systemctl command timed out"))??)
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
    /// One permit, held from the replacement of a binary until its probation has ended.
    replacing: Semaphore,
}

impl CapabilitySupervisor {
    /// Construct a supervisor managing capability binaries inside `bin_dir`.
    #[must_use]
    pub fn new(bin_dir: PathBuf, units: Arc<dyn UnitController>) -> Self {
        Self {
            bin_dir,
            units,
            probation: CAPABILITY_REGISTRATION_PROBATION,
            replacing: Semaphore::new(1),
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

    /// Claim the right to replace a binary on this host, or refuse while another replacement can
    /// still roll back. A second one would take an unproven binary for the previous good one.
    pub(crate) fn claim_replacement(&self) -> Result<SemaphorePermit<'_>> {
        self.replacing.try_acquire().map_err(|_| {
            failure("another pushed binary is still being installed on this host, try again")
        })
    }

    /// Atomically swap `bin_dir/kleya-<cap>d` with `staged`, a file that
    /// [`crate::push::receive_binary`] has received into `bin_dir`, and apply `restart_mode`:
    /// - `StageOnly`: swap on disk without killing active mount-holding units (`kleya-spaced`).
    /// - `RestartUnit`: keep `.previous`, restart unit, and roll back if the capability fails
    ///   to complete a fresh registration matching `expected_revision` on `kleyad.sock`
    ///   within `self.probation` (15 seconds).
    ///
    /// Only one installation runs at a time. Do not drop the future before it is done, because
    /// the rollback would be lost with it.
    pub async fn install_binary(
        &self,
        capability: &CapabilityName,
        staged: TempPath,
        expected_revision: &str,
        restart_mode: RestartMode,
        router: &BusRouter,
    ) -> Result<()> {
        validate_revision(expected_revision)?;
        verify_trusted_bin_dir(&self.bin_dir)?;
        assert_eq!(staged.parent(), Some(self.bin_dir.as_path()));
        let _replacing = self.claim_replacement()?;

        let target = self.bin_dir.join(capability_binary_name(capability));
        let previous = beside(&target, ".previous");
        let had_previous = target.try_exists()?;
        fs::set_permissions(&staged, fs::Permissions::from_mode(0o755))?;

        let prev_epoch = router
            .find_capability_with_epoch(capability, "default")
            .map_or(0, |(epoch, _)| epoch);

        if had_previous {
            let _ = fs::remove_file(&previous);
            fs::hard_link(&target, &previous)?;
        }
        staged.persist(&target).map_err(|e| e.error)?;
        flush_renamed(&self.bin_dir);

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
        Err(failure(format!(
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
            flush_renamed(dir);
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

    /// A file as the shared receiver leaves it in `dir`.
    fn staged(dir: &Path, bytes: &[u8]) -> Result<TempPath> {
        let file = crate::push::stage_in(dir)?;
        fs::write(file.path(), bytes)?;
        Ok(file.into_temp_path())
    }

    #[tokio::test(start_paused = true)]
    async fn unit_command_limit_is_exclusive() {
        for (seconds, passes) in [(29, true), (30, false), (31, false)] {
            let run = async move {
                tokio::time::sleep(Duration::from_secs(seconds)).await;
                Ok(ExitStatus::default())
            };
            assert_eq!(unit_command(run).await.is_ok(), passes, "{seconds} s");
        }
        assert_eq!(UNIT_COMMAND_LIMIT.as_secs(), 30);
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
        sup.install_binary(
            &spaces_cap,
            staged(&bin_dir, new_spaced)?,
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
        let err = sup
            .install_binary(
                &nodes_cap,
                staged(&bin_dir, new_noded)?,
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
            .map_err(|(_, m)| failure(m))?;
        let stale_err = sup
            .install_binary(
                &nodes_cap,
                staged(&bin_dir, new_noded)?,
                "rev2",
                RestartMode::RestartUnit,
                &router,
            )
            .await;
        assert!(stale_err.is_err());
        assert_eq!(fs::read(&noded_path)?, b"old-noded");
        Ok(())
    }

    /// The unit never registers, so the first installation uses its whole probation.
    #[tokio::test]
    async fn second_installation_is_refused_until_the_first_can_no_longer_roll_back() -> Result<()>
    {
        let tmp = tempfile::tempdir()?;
        fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o700))?;
        let units = Arc::new(MockUnits {
            restarts: AtomicUsize::new(0),
        });
        let sup = CapabilitySupervisor::new(tmp.path().to_path_buf(), units.clone())
            .with_probation(Duration::from_millis(200));
        let id = Arc::new(HostIdentity::generate_ephemeral()?);
        let ep = bind_endpoint(id.transport.clone(), vec![], true).await?;
        let router = BusRouter::new(ep, id, "rev1".into());
        let nodes = CapabilityName::new("nodes")?;
        let target = tmp.path().join("kleya-noded");
        fs::write(&target, b"old")?;

        let install = |bytes: &'static [u8]| {
            let staged = staged(tmp.path(), bytes);
            let (sup, nodes, router) = (&sup, &nodes, &router);
            async move {
                sup.install_binary(nodes, staged?, "rev2", RestartMode::RestartUnit, router)
                    .await
            }
        };
        let first = install(b"first");
        let second = async {
            while units.restarts.load(Ordering::SeqCst) == 0 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            let refused = install(b"second").await.unwrap_err().to_string();
            assert!(refused.contains("still being installed"), "{refused}");
            assert_eq!(fs::read(&target)?, b"first");
            assert_eq!(fs::read(tmp.path().join("kleya-noded.previous"))?, b"old");
            Ok::<_, kleya_core::Error>(())
        };
        let (first, second) = tokio::join!(first, second);
        second?;
        assert!(first.unwrap_err().to_string().contains("rolled back"));
        assert_eq!(fs::read(&target)?, b"old");
        assert_eq!(fs::read_dir(tmp.path())?.count(), 1);
        assert!(sup.claim_replacement().is_ok());
        Ok(())
    }
}
