//! `kleyad supervise`: runs the units of a host that has no systemd, such as a container.
//!
//! It starts as root from an executable that only root can change, and runs every other program as
//! the account of the configuration. Without root it runs them as its own account. It knows
//! nothing of what the units do.

mod account;
mod hook;
mod init;
mod log;
mod server;
mod trusted;
mod unit;

pub use init::run_as_init;
pub(crate) use server::read_line;

use crate::push::failure;
use account::Account;
use kleya_core::{
    limits::{SUPERVISE_INSTANCES_MAX, SUPERVISE_RESTART_SECONDS},
    Result,
};
use kleya_ipc::supervise::{SuperviseConfig, SuperviseRequest, SuperviseState, SuperviseUnit};
use log::Log;
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};
use tokio::{
    signal::unix::{signal, Signal, SignalKind},
    sync::oneshot,
    task::JoinSet,
};
use unit::{Handle, UnitId};

// A rollback looks at a unit before a failed one would start again.
const _: () =
    assert!(SUPERVISE_RESTART_SECONDS > crate::supervision::CAPABILITY_ROLLBACK_SETTLE.as_secs());

/// Where [`run`] finds and puts its files.
#[derive(Debug, Clone)]
pub struct SuperviseOptions {
    /// The configuration, which nobody but root and this account may be able to change.
    pub config: PathBuf,
    /// Directory of the socket.
    pub socket_dir: PathBuf,
    /// Runtime directory of the daemons, made for the account of the units.
    pub run_dir: PathBuf,
    /// Directory of the logs.
    pub log_dir: PathBuf,
}

/// The signals that end a container or a terminal session. Each of them stops the units.
pub(crate) struct StopSignals([Signal; 4]);

impl StopSignals {
    /// Take the signals from now on. Process 1 would otherwise not even get them.
    pub(crate) fn take() -> Result<Self> {
        Ok(Self([
            signal(SignalKind::terminate())?,
            signal(SignalKind::interrupt())?,
            signal(SignalKind::quit())?,
            signal(SignalKind::hangup())?,
        ]))
    }

    pub(crate) async fn recv(&mut self) {
        let [terminate, interrupt, quit, hangup] = &mut self.0;
        tokio::select! {
            _ = terminate.recv() => {}
            _ = interrupt.recv() => {}
            _ = quit.recv() => {}
            _ = hangup.recv() => {}
        }
    }
}

/// The units that exist, and whether new ones may still come.
#[derive(Default)]
struct Units {
    known: BTreeMap<UnitId, Handle>,
    is_closing: bool,
}

/// The configuration and the units that run from it.
pub(crate) struct Supervisor {
    config: SuperviseConfig,
    account: Arc<Account>,
    log_dir: PathBuf,
    units: Mutex<Units>,
}

impl Supervisor {
    fn new(config: SuperviseConfig, account: Account, log_dir: PathBuf) -> Self {
        Self {
            config,
            account: Arc::new(account),
            log_dir,
            units: Mutex::default(),
        }
    }

    fn units(&self) -> MutexGuard<'_, Units> {
        self.units.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The part of the configuration that a request means. A template needs an instance, and
    /// nothing else takes one.
    fn configured(&self, id: &UnitId) -> Option<&SuperviseUnit> {
        let unit = self.config.units.iter().find(|unit| unit.name == id.name)?;
        (unit.is_template() == id.instance.is_some()).then_some(unit)
    }

    fn state(&self, id: &UnitId) -> SuperviseState {
        if self.configured(id).is_none() {
            return SuperviseState::UnknownUnit;
        }
        let units = self.units();
        let known = units.known.get(id);
        known.map_or(SuperviseState::Stopped, Handle::state)
    }

    /// Order a restart. The answer comes when the unit runs again or could not be started.
    fn order(&self, id: &UnitId) -> std::result::Result<oneshot::Receiver<SuperviseState>, String> {
        let unit = self
            .configured(id)
            .ok_or("the configuration has no such unit")?;
        let mut units = self.units();
        if units.is_closing {
            return Err("the supervisor is stopping".into());
        }
        if !units.known.contains_key(id) {
            let instances = units.known.keys().filter(|id| id.instance.is_some());
            if id.instance.is_some() && instances.count() >= SUPERVISE_INSTANCES_MAX {
                return Err(format!(
                    "there have been {SUPERVISE_INSTANCES_MAX} instances already"
                ));
            }
            let log = Log::of(unit.output, &self.log_dir, id, &self.account)
                .map_err(|e| format!("cannot make a pipe for its output: {e}"))?;
            let handle = Handle::new(id.clone(), unit.clone(), Arc::clone(&self.account), log);
            units.known.insert(id.clone(), handle);
        }
        Ok(units.known[id].restart())
    }

    async fn restart(&self, id: &UnitId) -> SuperviseState {
        if self.configured(id).is_none() {
            return SuperviseState::UnknownUnit;
        }
        match self.order(id) {
            Ok(answer) => answer.await.unwrap_or(SuperviseState::Failed),
            Err(reason) => {
                tracing::warn!("cannot start {id}: {reason}");
                SuperviseState::Failed
            }
        }
    }

    /// Start every unit that is no template, each after the one before it.
    async fn start_all(&self) {
        for unit in self.config.units.iter().filter(|unit| !unit.is_template()) {
            let id = UnitId {
                name: unit.name.clone(),
                instance: None,
            };
            self.restart(&id).await;
        }
    }

    /// Tell every instance of `unit` to stop. The tasks end when the instances have.
    fn stop_instances(&self, unit: &SuperviseUnit) -> JoinSet<()> {
        let mut stopping = JoinSet::new();
        for (id, handle) in &mut self.units().known {
            if id.name == unit.name {
                if let Some(ended) = handle.stop() {
                    stopping.spawn(ended);
                }
            }
        }
        stopping
    }

    /// Stop the units in the opposite order of their start. Instances of one template stop at the
    /// same time, so the limits of the configuration hold however many there are.
    async fn stop_all(&self) {
        self.units().is_closing = true;
        for unit in self.config.units.iter().rev() {
            let mut stopping = self.stop_instances(unit);
            while stopping.join_next().await.is_some() {}
        }
    }

    pub(crate) async fn answer(&self, request: SuperviseRequest) -> SuperviseState {
        use kleya_ipc::supervise::SuperviseAction::{Restart, State};
        let id = UnitId {
            name: request.unit,
            instance: request.instance,
        };
        match request.action {
            State => self.state(&id),
            Restart => self.restart(&id).await,
        }
    }
}

/// Run the units until a signal asks for the end, and stop them.
pub async fn run(options: SuperviseOptions) -> Result<()> {
    // First, so that a container that is stopped while it starts still ends in order.
    let mut stop = StopSignals::take()?;
    rustix::process::umask(rustix::fs::Mode::from_raw_mode(0o022));
    trusted::check_own_executable()?;
    let config = trusted::read_config(&options.config)?;
    let account = Account::of(&config.user)?;
    trusted::make_dir_for(&options.run_dir, &account)?;
    trusted::make_own_dir(&options.socket_dir, 0o755)?;
    trusted::make_own_dir(&options.log_dir, 0o755)?;
    let listener = server::bind(&options.socket_dir, &account)?;

    let supervisor = Arc::new(Supervisor::new(config, account, options.log_dir));
    let serving = tokio::spawn(server::serve(listener, Arc::clone(&supervisor)));
    tracing::info!(
        "kleyad {} supervises {} units as {}; their logs are in {}",
        env!("CARGO_PKG_VERSION"),
        supervisor.config.units.len(),
        supervisor.config.user,
        supervisor.log_dir.display(),
    );
    tokio::select! {
        biased;
        () = stop.recv() => {}
        () = async {
            supervisor.start_all().await;
            std::future::pending::<()>().await;
        } => {}
    }
    tracing::info!("stopping all units");
    supervisor.stop_all().await;
    serving.abort();
    tracing::info!("all units have ended");
    Ok(())
}

/// An error of the supervisor that names what to repair.
fn refuse(reason: impl Into<String>) -> kleya_core::Error {
    failure(reason)
}
