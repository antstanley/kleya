//! Capability binary installation, atomic swap, 15-second registration probation
//! rollback, and independent systemd/local unit supervision hooks.

use crate::push::{failure, flush_renamed};
pub use crate::units::{
    capability_binary_name, capability_unit_name, SystemdUnitController, UnitController,
};
use kleya_core::{
    limits::{
        BINARY_PUSH_ACCEPT_SECONDS_MAX, BINARY_PUSH_BODY_SECONDS_MAX,
        BINARY_PUSH_EXCHANGE_SECONDS_MAX, UNIT_COMMAND_SECONDS_MAX, UNIT_STATE_SECONDS_MAX,
    },
    CapabilityName, Error, Result,
};
use kleya_ipc::{
    validate_revision, verify_trusted_bin_dir, verify_trusted_executable, RestartMode,
};
use kleya_net::router::BusRouter;
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tempfile::TempPath;
use tokio::sync::{Mutex, Semaphore, SemaphorePermit};

/// Maximum time a restarted capability has to re-register on `kleyad.sock` before rollback.
pub const CAPABILITY_REGISTRATION_PROBATION: Duration = Duration::from_secs(15);

/// Time the previous binary has to register after a rollback before the state of its unit decides.
/// One that ends as soon as it starts has done so by then, and the units of a Node wait 5 seconds
/// (`RestartSec`) before they try again.
pub const CAPABILITY_ROLLBACK_SETTLE: Duration = Duration::from_secs(3);

const _: () = assert!(CAPABILITY_ROLLBACK_SETTLE.as_secs() < 5);

// A controller waits longer than an installation can take: the body, the restart of the unit,
// the registration probation, the restart of the previous binary, and the look at its unit.
const _: () = assert!(
    BINARY_PUSH_EXCHANGE_SECONDS_MAX
        > BINARY_PUSH_ACCEPT_SECONDS_MAX
            + BINARY_PUSH_BODY_SECONDS_MAX
            + 2 * UNIT_COMMAND_SECONDS_MAX
            + CAPABILITY_REGISTRATION_PROBATION.as_secs()
            + CAPABILITY_ROLLBACK_SETTLE.as_secs()
            + UNIT_STATE_SECONDS_MAX
);

mod spaces;

const REGISTRATION_POLL: Duration = Duration::from_millis(50);

/// Capability installation and rollback supervisor owned by `kleyad`.
pub struct CapabilitySupervisor {
    bin_dir: PathBuf,
    units: Arc<dyn UnitController>,
    probation: Duration,
    /// One permit, held from the replacement of a binary until its probation has ended.
    replacing: Semaphore,
    /// Base directory of the state of Spaces, where one may have left a local store.
    spaces_dir: Option<PathBuf>,
    /// Held while the unit of a Space is started, so that a second start does not restart it.
    starting: Mutex<()>,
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
            spaces_dir: None,
            starting: Mutex::new(()),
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

        let prev_epoch = registration_epoch(router, capability);

        if had_previous {
            let _ = fs::remove_file(&previous);
            fs::hard_link(&target, &previous)?;
        }
        staged.persist(&target).map_err(|e| e.error)?;
        flush_renamed(&self.bin_dir);

        if restart_mode == RestartMode::StageOnly {
            return Ok(());
        }
        let started = match self.units.restart(capability, "default").await {
            Ok(()) => {
                let wanted = Some(expected_revision);
                registered(
                    router,
                    (capability, "default"),
                    wanted,
                    prev_epoch,
                    self.probation,
                )
                .await
            }
            Err(e) => Err(e),
        };
        let Err(cause) = started else {
            return Ok(());
        };
        let previous = had_previous.then_some(previous.as_path());
        Err(self
            .roll_back(capability, &target, previous, &cause, router)
            .await)
    }

    /// Put the previous binary back, if there was one, and restart the unit with it, also after a
    /// restart that failed, because that may have stopped the unit. Returns the error for the
    /// controller. It begins with whatever is still wrong, since a long reason is cut at its end.
    async fn roll_back(
        &self,
        capability: &CapabilityName,
        target: &Path,
        previous: Option<&Path>,
        cause: &Error,
        router: &BusRouter,
    ) -> Error {
        assert_ne!(Some(target), previous);
        let unit = capability_unit_name(capability, "default");
        let mut restored = false;
        let binary = match previous.map(|previous| restore_previous(target, previous)) {
            Some(Ok(())) => {
                restored = true;
                "the previous binary is back in place"
            }
            Some(Err(error)) => {
                tracing::error!(%error, ?previous, "cannot put the previous binary back");
                "the previous binary could NOT be put back"
            }
            None => "there is no previous binary",
        };
        let mut restarted = false;
        if restored {
            let epoch = registration_epoch(router, capability);
            let again = self.units.restart(capability, "default").await;
            restarted = again.is_ok();
            if let Err(error) = again {
                tracing::error!(%error, "cannot restart a unit with its previous binary");
            } else {
                // systemd also reports success for a program that ends as soon as it has started.
                let settle = CAPABILITY_ROLLBACK_SETTLE.min(self.probation);
                let _ = registered(router, (capability, "default"), None, epoch, settle).await;
            }
        }
        let state = match self.units.is_running(capability, "default").await {
            Ok(true) if restarted => return failure(format!("{cause}; rolled back")),
            Ok(true) if restored => "is running but was not restarted",
            Ok(true) => "is running",
            Ok(false) => "is NOT running, start it on that host",
            Err(_) => "may not be running, check it on that host",
        };
        failure(format!("{unit} {state}; {binary}: {cause}"))
    }

    /// Enable a capability instance unit.
    ///
    /// `spaces` as a whole has no unit. Each Space has a daemon of its own, which starts from the
    /// binary on disk when the Space is mounted, so nothing but that binary is needed.
    pub async fn enable(&self, capability: &CapabilityName, instance: &str) -> Result<()> {
        kleya_ipc::validate_instance_id(instance)?;
        if capability.as_str() == "spaces" && instance == "default" {
            let name = capability_binary_name(capability);
            return match verify_trusted_executable(&self.bin_dir, &name) {
                Ok(_) => Ok(()),
                Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {
                    Err(failure(format!("{name} is not installed on that host")))
                }
                Err(e) => Err(e),
            };
        }
        self.units.enable(capability, instance).await
    }

    /// Disable a capability instance unit.
    pub async fn disable(&self, capability: &CapabilityName, instance: &str) -> Result<()> {
        kleya_ipc::validate_instance_id(instance)?;
        self.units.disable(capability, instance).await
    }
}

/// The epoch of the present registration of a capability, or 0.
fn registration_epoch(router: &BusRouter, capability: &CapabilityName) -> u64 {
    let found = router.find_capability_with_epoch(capability, "default");
    found.map_or(0, |(epoch, _)| epoch)
}

/// Wait less than `limit` for a registration that is newer than `epoch`, and has `revision` if one
/// is given.
async fn registered(
    router: &BusRouter,
    (capability, instance): (&CapabilityName, &str),
    revision: Option<&str>,
    epoch: u64,
    limit: Duration,
) -> Result<()> {
    assert_ne!(revision, Some(""));
    assert!(!limit.is_zero());
    let deadline = tokio::time::Instant::now() + limit;
    while tokio::time::Instant::now() < deadline {
        if let Some((found, desc)) = router.find_capability_with_epoch(capability, instance) {
            if found > epoch && revision.is_none_or(|revision| desc.revision == revision) {
                return Ok(());
            }
        }
        tokio::time::sleep(REGISTRATION_POLL).await;
    }
    Err(failure(format!(
        "capability {capability}/{instance} failed to register within {}s",
        limit.as_secs()
    )))
}

fn beside(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

fn restore_previous(target: &Path, previous: &Path) -> Result<()> {
    fs::rename(previous, target)?;
    if let Some(dir) = target.parent() {
        flush_renamed(dir);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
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
        async fn is_running(&self, _cap: &CapabilityName, _inst: &str) -> Result<bool> {
            Ok(true)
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

    /// Units whose first restarts end as listed, and that then run, do not run or do not tell.
    struct FaultyUnits {
        restarts: std::sync::Mutex<Vec<bool>>,
        running: Option<bool>,
        /// A file that the first restart removes.
        loses: std::sync::Mutex<Option<PathBuf>>,
    }

    impl FaultyUnits {
        fn new(restarts: &[bool], running: Option<bool>) -> Self {
            Self {
                restarts: std::sync::Mutex::new(restarts.to_vec()),
                running,
                loses: std::sync::Mutex::default(),
            }
        }
    }

    #[async_trait]
    impl UnitController for FaultyUnits {
        async fn restart(&self, _cap: &CapabilityName, _inst: &str) -> Result<()> {
            if let Some(lost) = self.loses.lock().unwrap().take() {
                fs::remove_file(lost)?;
            }
            let ends_well = self.restarts.lock().unwrap().remove(0);
            ends_well
                .then_some(())
                .ok_or_else(|| failure("cannot restart it: a reason"))
        }
        async fn is_running(&self, _cap: &CapabilityName, _inst: &str) -> Result<bool> {
            self.running.ok_or_else(|| failure("no answer"))
        }
        async fn enable(&self, _cap: &CapabilityName, _inst: &str) -> Result<()> {
            Ok(())
        }
        async fn disable(&self, _cap: &CapabilityName, _inst: &str) -> Result<()> {
            Ok(())
        }
    }

    /// Install a binary that never registers over `old`, and return the error with the binary
    /// left behind.
    async fn failed_install(
        units: FaultyUnits,
        old: Option<&[u8]>,
        lose_previous: bool,
    ) -> Result<(String, Vec<u8>)> {
        let tmp = tempfile::tempdir()?;
        fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o700))?;
        let target = tmp.path().join("kleya-noded");
        if let Some(old) = old {
            fs::write(&target, old)?;
        }
        if lose_previous {
            *units.loses.lock().unwrap() = Some(beside(&target, ".previous"));
        }
        let units = Arc::new(units);
        let sup = CapabilitySupervisor::new(tmp.path().to_path_buf(), units.clone())
            .with_probation(Duration::from_millis(20));
        let id = Arc::new(HostIdentity::generate_ephemeral()?);
        let ep = bind_endpoint(id.transport.clone(), vec![], true).await?;
        let router = BusRouter::new(ep, id, "rev1".into());
        let nodes = CapabilityName::new("nodes")?;
        let new = staged(tmp.path(), b"new")?;
        let mode = RestartMode::RestartUnit;
        let failed = sup.install_binary(&nodes, new, "rev2", mode, &router).await;
        assert!(units.restarts.lock().unwrap().is_empty());
        assert_eq!(fs::read_dir(tmp.path())?.count(), 1);
        Ok((failed.unwrap_err().to_string(), fs::read(&target)?))
    }

    const RESTART: &str = "cannot restart it: a reason";
    const REGISTRATION: &str = "failed to register";

    #[tokio::test]
    async fn failed_restart_is_reported_with_what_is_left_of_the_service() -> Result<()> {
        let (ran, off) = (Some(true), Some(false));
        let kept = "is running but was not restarted;";
        for (restarts, running, says, cause) in [
            ([true, true], ran, "", REGISTRATION),
            ([false, true], ran, "", RESTART),
            ([false, false], ran, kept, RESTART),
            ([true, false], ran, kept, REGISTRATION),
            ([false, false], off, "is NOT running", RESTART),
            ([true, false], off, "is NOT running", REGISTRATION),
            ([true, true], off, "is NOT running", REGISTRATION),
            ([false, false], None, "may not be running", RESTART),
            ([true, true], None, "may not be running", REGISTRATION),
        ] {
            let case = format!("{restarts:?} {running:?}");
            let units = FaultyUnits::new(&restarts, running);
            let (error, left) = failed_install(units, Some(b"old"), false).await?;
            assert_eq!(left, b"old", "{case}");
            assert!(error.contains(cause), "{case}: {error}");
            if says.is_empty() {
                assert!(error.ends_with("; rolled back"), "{case}: {error}");
                continue;
            }
            // The reason may be cut at its end, so the state comes first.
            let state = error.find(&format!("kleya-noded.service {says}"));
            assert!(
                state.unwrap() < error.find(cause).unwrap(),
                "{case}: {error}"
            );
            assert!(error.contains("; the previous binary is back in place: "));
        }
        Ok(())
    }

    #[tokio::test]
    async fn binary_that_cannot_be_rolled_back_is_reported_with_the_state_of_the_service(
    ) -> Result<()> {
        for (old, says) in [
            (
                Some(&b"old"[..]),
                "; the previous binary could NOT be put back: ",
            ),
            (None, "; there is no previous binary: "),
        ] {
            for (first, cause) in [(true, REGISTRATION), (false, RESTART)] {
                for (running, state) in [(true, "is running;"), (false, "is NOT running, ")] {
                    let units = FaultyUnits::new(&[first], Some(running));
                    let (error, left) = failed_install(units, old, old.is_some()).await?;
                    assert_eq!(left, b"new");
                    for part in [says, cause, state] {
                        assert!(error.contains(part), "{part}: {error}");
                    }
                    assert!(!error.contains("rolled back"), "{error}");
                }
            }
        }
        Ok(())
    }

    /// Units that cannot be enabled or disabled, and whose first restart fails. The second starts a
    /// daemon that registers or ends at once.
    struct Rollback {
        restarted: std::sync::Mutex<Vec<tokio::time::Instant>>,
        router: Arc<BusRouter>,
        registers: bool,
    }

    const ENDS_AFTER: Duration = Duration::from_millis(20);

    #[async_trait]
    impl UnitController for Rollback {
        async fn restart(&self, cap: &CapabilityName, _inst: &str) -> Result<()> {
            let mut restarted = self.restarted.lock().unwrap();
            restarted.push(tokio::time::Instant::now());
            if restarted.len() == 1 {
                return Err(failure(RESTART));
            }
            if self.registers {
                let descriptor = kleya_ipc::CapabilityDescriptor {
                    capability: cap.clone(),
                    instance: "default".into(),
                    alpn: kleya_core::AlpnName::node_v1(),
                    route_key: None,
                    auth_policy: kleya_ipc::CapabilityAuthPolicy::PairedControllerOnly,
                    control_socket: "/tmp/kleya-noded-test.sock".into(),
                    revision: "rev1".into(),
                    ipc_version: kleya_core::IpcVersion::V1,
                };
                let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
                let registered = self.router.register_capability(descriptor, tx);
                registered.map_err(|(_, reason)| failure(reason))?;
            }
            Ok(())
        }
        async fn is_running(&self, _cap: &CapabilityName, _inst: &str) -> Result<bool> {
            let last = *self.restarted.lock().unwrap().last().unwrap();
            Ok(self.registers || last.elapsed() < ENDS_AFTER)
        }
        async fn enable(&self, _cap: &CapabilityName, _inst: &str) -> Result<()> {
            Err(failure("no unit to enable"))
        }
        async fn disable(&self, _cap: &CapabilityName, _inst: &str) -> Result<()> {
            Err(failure("no unit to disable"))
        }
    }

    type Lab = (tempfile::TempDir, CapabilitySupervisor, Arc<BusRouter>);

    async fn rollback_lab(registers: bool) -> Result<Lab> {
        let tmp = tempfile::tempdir()?;
        fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o700))?;
        let id = Arc::new(HostIdentity::generate_ephemeral()?);
        let ep = bind_endpoint(id.transport.clone(), vec![], true).await?;
        let router = Arc::new(BusRouter::new(ep, id, "rev1".into()));
        let units = Rollback {
            restarted: std::sync::Mutex::default(),
            router: Arc::clone(&router),
            registers,
        };
        let sup = CapabilitySupervisor::new(tmp.path().to_path_buf(), Arc::new(units));
        Ok((tmp, sup, router))
    }

    #[tokio::test]
    async fn previous_binary_that_ends_at_once_is_not_reported_as_rolled_back() -> Result<()> {
        for registers in [true, false] {
            // The whole settling time passes only if nothing registers.
            let (tmp, sup, router) = rollback_lab(registers).await?;
            let target = tmp.path().join("kleya-noded");
            fs::write(&target, b"old")?;
            let nodes = CapabilityName::new("nodes")?;
            let new = staged(tmp.path(), b"new")?;
            let mode = RestartMode::RestartUnit;
            let started = tokio::time::Instant::now();
            let failed = sup.install_binary(&nodes, new, "rev2", mode, &router).await;
            let error = failed.unwrap_err().to_string();
            assert_eq!(fs::read(&target)?, b"old");
            assert_eq!(error.ends_with("; rolled back"), registers, "{error}");
            assert_eq!(error.contains("is NOT running"), !registers, "{error}");
            let settled = started.elapsed() >= CAPABILITY_ROLLBACK_SETTLE;
            assert_eq!(settled, !registers);
        }
        Ok(())
    }

    #[tokio::test]
    async fn spaces_are_enabled_by_their_binary_alone() -> Result<()> {
        let (tmp, sup, _) = rollback_lab(false).await?;
        let spaces = CapabilityName::new("spaces")?;
        let absent = sup.enable(&spaces, "default").await.unwrap_err();
        let absent = absent.to_string();
        assert!(absent.contains("kleya-spaced is not installed"), "{absent}");
        let binary = tmp.path().join("kleya-spaced");
        fs::write(&binary, b"spaced")?;
        for (mode, enabled) in [(0o755, true), (0o775, false), (0o644, false)] {
            fs::set_permissions(&binary, fs::Permissions::from_mode(mode))?;
            let outcome = sup.enable(&spaces, "default").await;
            assert_eq!(outcome.is_ok(), enabled, "{mode:o}: {outcome:?}");
        }
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o755))?;
        // Everything else is up to the units: one Space, another capability, and disabling.
        let nodes = CapabilityName::new("nodes")?;
        fs::copy(&binary, tmp.path().join("kleya-noded"))?;
        for refused in [
            sup.enable(&spaces, "work").await,
            sup.enable(&nodes, "default").await,
            sup.disable(&spaces, "default").await,
        ] {
            assert!(refused.unwrap_err().to_string().contains("no unit to"));
        }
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
