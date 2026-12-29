//! Starts the daemon of a Space on a Node, and finds Spaces whose daemon should run.
//!
//! A Space that is unmounted for good leaves no local store, and its daemon ends. Every other one
//! has to run, also after the Node has restarted: only its daemon can say what was not stored.
//! So the store itself says which daemons to start, and no unit has to be enabled for that.

use super::{registered, CapabilitySupervisor, CAPABILITY_REGISTRATION_PROBATION};
use crate::push::{failure, CORE_RPC_TIMEOUT};
use kleya_core::{
    limits::{SPACE_START_SECONDS_MAX, UNIT_COMMAND_SECONDS_MAX, UNIT_STATE_SECONDS_MAX},
    CapabilityName, Result,
};
use kleya_ipc::{has_local_store, spaces_with_state, validate_instance_id};
use kleya_net::router::BusRouter;
use std::{path::PathBuf, time::Duration};
use tokio::{task::JoinSet, time::Instant};

const START_LIMIT: Duration = Duration::from_secs(SPACE_START_SECONDS_MAX);
/// Pause between two looks at a unit that runs and is not registered.
const ENDING_POLL: Duration = Duration::from_secs(1);

// A controller still waits when a start has reached its limit, and one start fits into it.
const _: () = assert!(SPACE_START_SECONDS_MAX < CORE_RPC_TIMEOUT.as_secs());
const _: () = assert!(
    SPACE_START_SECONDS_MAX
        >= UNIT_STATE_SECONDS_MAX
            + UNIT_COMMAND_SECONDS_MAX
            + CAPABILITY_REGISTRATION_PROBATION.as_secs()
);

impl CapabilitySupervisor {
    /// Look for the local stores of Spaces below `spaces_dir`.
    #[must_use]
    pub fn with_spaces_dir(mut self, spaces_dir: PathBuf) -> Self {
        self.spaces_dir = Some(spaces_dir);
        self
    }

    /// Whether this host may have edits of `space` that are stored nowhere else.
    ///
    /// The volume of a store may not answer for a while, so another thread looks.
    pub(crate) async fn has_store_of(&self, space: &str) -> bool {
        let Some(dir) = self.spaces_dir.clone() else {
            return false;
        };
        let space = space.to_owned();
        let looked = tokio::task::spawn_blocking(move || has_local_store(&dir, &space));
        looked.await.unwrap_or(true)
    }

    /// Start the daemon of `space` unless it is registered, and wait until it is.
    pub(crate) async fn start_space(&self, space: &str, router: &BusRouter) -> Result<()> {
        validate_instance_id(space)?;
        let spaces = CapabilityName::new("spaces")?;
        if router.find_capability(&spaces, space).is_some() {
            return Ok(());
        }
        let start = self.run_until_registered(&spaces, space, router);
        let late = || {
            failure(format!(
                "the daemon of space '{space}' did not start within {} s",
                START_LIMIT.as_secs()
            ))
        };
        let started = tokio::time::timeout(START_LIMIT, start).await;
        started.map_err(|_| late())?
    }

    /// Start the unit of `space` unless it runs, and wait until its daemon is registered.
    ///
    /// A unit that runs may be ending after an unmount. Nothing else starts it again then, so it
    /// is looked at until the wait is over.
    async fn run_until_registered(
        &self,
        spaces: &CapabilityName,
        space: &str,
        router: &BusRouter,
    ) -> Result<()> {
        let mut is_started = self.run_unit_of(spaces, space).await?;
        let mut deadline = Instant::now() + self.probation;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                let limit = self.probation.as_secs();
                return Err(failure(format!(
                    "capability {spaces}/{space} failed to register within {limit}s"
                )));
            }
            let wait = if is_started {
                left
            } else {
                left.min(ENDING_POLL)
            };
            if registered(router, (spaces, space), None, 0, wait)
                .await
                .is_ok()
            {
                return Ok(());
            }
            if !is_started && self.run_unit_of(spaces, space).await? {
                is_started = true;
                deadline = Instant::now() + self.probation;
            }
        }
    }

    /// Start the unit of a Space. One that runs is left alone, because it may have a mount.
    /// Returns whether it was started here.
    async fn run_unit_of(&self, spaces: &CapabilityName, space: &str) -> Result<bool> {
        let _one = self.starting.lock().await;
        if self.units.is_running(spaces, space).await? {
            return Ok(false);
        }
        // A restart starts a stopped unit, and it is the one right that `kleyad` has.
        self.units.restart(spaces, space).await.map(|()| true)
    }

    /// Start the daemon of every Space that has left a local store here. Called once, when
    /// `kleyad` starts. A volume that does not answer holds up only its own Space.
    pub(crate) async fn start_spaces_with_a_store(&self) {
        let Some(dir) = &self.spaces_dir else {
            return;
        };
        let (known, spaces) = match (spaces_with_state(dir), CapabilityName::new("spaces")) {
            (Ok(known), Ok(spaces)) => (known, spaces),
            (Err(err), _) | (_, Err(err)) => {
                tracing::warn!(dir = %dir.display(), error = %err, "cannot look for local stores");
                return;
            }
        };
        let mut looks = JoinSet::new();
        for space in known {
            let dir = dir.clone();
            looks.spawn_blocking(move || has_local_store(&dir, &space).then_some(space));
        }
        while let Some(looked) = looks.join_next().await {
            let Ok(Some(space)) = looked else { continue };
            match self.run_unit_of(&spaces, &space).await {
                Ok(_) => tracing::info!(space, "the daemon of a Space with a local store runs"),
                Err(err) => {
                    tracing::warn!(space, error = %err, "a Space with a local store has no daemon");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use kleya_core::{AlpnName, Blake3Digest, IpcVersion};
    use kleya_ipc::{CapabilityAuthPolicy, CapabilityDescriptor};
    use kleya_net::{identity::HostIdentity, transport::bind_endpoint};
    use std::{
        collections::BTreeSet,
        fs,
        path::Path,
        sync::{Arc, Mutex},
    };

    /// Units of Spaces. One that is started registers, unless it is `broken`.
    struct Units {
        running: Mutex<BTreeSet<String>>,
        started: Mutex<Vec<String>>,
        router: Arc<BusRouter>,
    }

    fn register(router: &BusRouter, space: &str) {
        let descriptor = CapabilityDescriptor {
            capability: CapabilityName::new("spaces").unwrap(),
            instance: space.into(),
            alpn: AlpnName::space_v1(),
            route_key: Some(Blake3Digest::from_bytes(
                blake3::hash(space.as_bytes()).as_bytes(),
            )),
            auth_policy: CapabilityAuthPolicy::CapabilityE2e,
            control_socket: "/tmp/kleya-space-test.sock".into(),
            revision: "rev1".into(),
            ipc_version: IpcVersion::V1,
        };
        let (events, _) = tokio::sync::mpsc::unbounded_channel();
        router.register_capability(descriptor, events).unwrap();
    }

    #[async_trait]
    impl crate::units::UnitController for Units {
        async fn restart(&self, capability: &CapabilityName, space: &str) -> Result<()> {
            assert_eq!(capability.as_str(), "spaces");
            self.started.lock().unwrap().push(space.into());
            if space == "absent" {
                return Err(failure("there is no such unit"));
            }
            self.running.lock().unwrap().insert(space.into());
            if space != "broken" {
                register(&self.router, space);
            }
            Ok(())
        }
        async fn is_running(&self, _: &CapabilityName, space: &str) -> Result<bool> {
            Ok(self.running.lock().unwrap().contains(space))
        }
        async fn enable(&self, _: &CapabilityName, _: &str) -> Result<()> {
            unreachable!("enabling a unit takes a right that kleyad does not have")
        }
        async fn disable(&self, _: &CapabilityName, _: &str) -> Result<()> {
            unreachable!("no Space is disabled")
        }
    }

    async fn lab(spaces_dir: &Path) -> (CapabilitySupervisor, Arc<Units>) {
        let id = Arc::new(HostIdentity::generate_ephemeral().unwrap());
        let endpoint = bind_endpoint(id.transport.clone(), vec![], true).await;
        let router = Arc::new(BusRouter::new(endpoint.unwrap(), id, "rev1".into()));
        let units = Arc::new(Units {
            running: Mutex::default(),
            started: Mutex::default(),
            router,
        });
        let supervisor = CapabilitySupervisor::new(spaces_dir.join("bin"), units.clone())
            .with_probation(Duration::from_millis(100))
            .with_spaces_dir(spaces_dir.to_path_buf());
        (supervisor, units)
    }

    #[tokio::test]
    async fn a_space_is_started_once_and_never_restarted() {
        let tmp = tempfile::tempdir().unwrap();
        let (supervisor, units) = lab(tmp.path()).await;
        for _ in 0..2 {
            supervisor.start_space("work", &units.router).await.unwrap();
        }
        // One that somebody has started by hand has no unit, and needs none.
        register(&units.router, "by-hand");
        let by_hand = supervisor.start_space("by-hand", &units.router).await;
        assert!(by_hand.is_ok());
        assert_eq!(*units.started.lock().unwrap(), ["work"]);

        for _ in 0..2 {
            let failed = supervisor.start_space("broken", &units.router).await;
            let said = failed.unwrap_err().to_string();
            assert!(said.contains("spaces/broken failed to register"), "{said}");
        }
        let absent = supervisor.start_space("absent", &units.router).await;
        assert!(absent.unwrap_err().to_string().contains("no such unit"));
        // It runs without having registered, and may have a mount.
        assert_eq!(*units.started.lock().unwrap(), ["work", "broken", "absent"]);
        let invalid = supervisor.start_space("../x", &units.router).await;
        assert!(invalid.is_err());
    }

    /// An unmount has just been answered: the daemon has no registration any more, and its unit
    /// runs until the process has ended.
    #[tokio::test]
    async fn a_unit_that_is_still_ending_is_started_again() {
        let tmp = tempfile::tempdir().unwrap();
        let (supervisor, units) = lab(tmp.path()).await;
        let supervisor = supervisor.with_probation(ENDING_POLL * 3);
        units.running.lock().unwrap().insert("work".into());
        let ending = async {
            tokio::time::sleep(ENDING_POLL / 2).await;
            units.running.lock().unwrap().remove("work");
        };
        let (started, ()) = tokio::join!(supervisor.start_space("work", &units.router), ending);
        started.unwrap();
        assert_eq!(*units.started.lock().unwrap(), ["work"]);

        // One that does not end is not restarted, because it may have a mount.
        units.running.lock().unwrap().insert("stays".into());
        let stays = supervisor.start_space("stays", &units.router).await;
        assert!(stays
            .unwrap_err()
            .to_string()
            .contains("failed to register"));
        assert_eq!(*units.started.lock().unwrap(), ["work"]);
    }

    #[tokio::test]
    async fn every_space_with_a_store_is_started_with_the_node() {
        let tmp = tempfile::tempdir().unwrap();
        let (supervisor, units) = lab(tmp.path()).await;
        supervisor.start_spaces_with_a_store().await;
        assert_eq!(units.started.lock().unwrap().len(), 0);
        for space in ["absent", "docs", "runs", "work"] {
            let store = tmp.path().join(space).join("store");
            fs::create_dir_all(&store).unwrap();
            fs::write(store.join("store.json"), "{}").unwrap();
        }
        fs::create_dir_all(tmp.path().join("unmounted")).unwrap();
        // Its disk is not connected, so it may have a store.
        fs::create_dir_all(tmp.path().join("elsewhere")).unwrap();
        let id = "0".repeat(64);
        let place = format!(r#"{{"path":"/no-such-disk/elsewhere","place_id":"{id}"}}"#);
        let record = format!(r#"{{"version":1,"current":{place}}}"#);
        fs::write(tmp.path().join("elsewhere/store-location.json"), record).unwrap();
        units.running.lock().unwrap().insert("runs".into());
        supervisor.start_spaces_with_a_store().await;
        // That one cannot be started does not keep the others from it.
        let mut started = units.started.lock().unwrap().clone();
        started.sort();
        assert_eq!(started, ["absent", "docs", "elsewhere", "work"]);
        for kept in ["work", "elsewhere"] {
            assert!(supervisor.has_store_of(kept).await, "{kept}");
        }
        assert!(!supervisor.has_store_of("unmounted").await);
    }
}
