//! Top-level `kleyad serve` and `kleyad fingerprint` lifecycle wiring.

use crate::{
    core_session::DaemonCoreHandler,
    push,
    supervision::{CapabilitySupervisor, SystemdUnitController, UnitController},
    units::SupervisedUnitController,
    update::{CoreUpdater, Seat},
    LOCAL_REVISION,
};
use kleya_core::{AlpnName, Error, Result};
use kleya_ipc::{is_system_runtime_dir, resolve_runtime_dir, spaces_state_dir, HostBindingState};
use kleya_net::{
    identity::{load_host_binding, HostIdentity},
    parse_endpoint_id, records,
    router::{BusRouter, BusServer},
    storage,
    transport::{bind_endpoint, build_endpoint_addr, close_endpoint, dial_alpn},
};
use std::{
    future::Future,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio_util::sync::CancellationToken;

/// Default workstation inactivity timeout when zero capabilities or sessions are active (15 minutes).
pub const WORKSTATION_IDLE_TIMEOUT: Duration = Duration::from_mins(15);

const NODE_RECONNECT_BASE: Duration = Duration::from_millis(250);
const NODE_RECONNECT_CAP: Duration = Duration::from_secs(5);
const IDLE_CHECK_INTERVAL: Duration = Duration::from_secs(5);

/// Configuration options for [`run_daemon`].
#[derive(Debug, Clone, Default)]
pub struct ServeOptions {
    /// Override persistent state directory (`identity`, `pqc_identity`, `lock`).
    pub state_dir: Option<PathBuf>,
    /// Override Unix-socket runtime directory (`kleyad.sock`, `kleyad-streams.sock`).
    pub run_dir: Option<PathBuf>,
    /// Override trusted binary directory.
    pub bin_dir: Option<PathBuf>,
    /// Use Linux Node defaults (`/var/lib/kleya`, `/run/kleya`, `/opt/kleya/bin`).
    pub system_node: bool,
    /// Bind loopback-only `iroh` endpoint (offline tests).
    pub loopback_only: bool,
    /// Optional workstation inactivity timeout override (`None` uses 15m on workstations, disabled on `system_node`).
    pub idle_timeout_override: Option<Duration>,
    /// Socket of `kleyad supervise`, which then controls the units instead of systemd.
    pub supervisor: Option<PathBuf>,
    /// Arguments of the `kleyad` that an `InstallCore` update starts in place of this one.
    pub restart_args: Vec<String>,
}

/// Resolve the persistent state directory (`~/.config/kleya/daemon` or `/var/lib/kleya`).
pub fn resolve_state_dir(override_dir: Option<&Path>, system_node: bool) -> Result<PathBuf> {
    if let Some(dir) = override_dir {
        return Ok(dir.to_path_buf());
    }
    if system_node {
        return Ok(PathBuf::from("/var/lib/kleya"));
    }
    let home = std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .ok_or_else(|| {
            Error::Io(std::io::Error::other(
                "HOME must be set to an absolute path",
            ))
        })?;
    Ok(home.join(".config/kleya/daemon"))
}

/// Print the composite v3 BLAKE3 host fingerprint (`kleya 2026-12-21 host fingerprint v3`)
/// for an existing durable host identity without silently creating keys.
#[allow(clippy::print_stdout)] // The fingerprint consists of hexadecimal digits.
pub fn print_fingerprint(state_dir: Option<&Path>, system_node: bool) -> Result<()> {
    let dir = resolve_state_dir(state_dir, system_node)?;
    let identity = HostIdentity::load_or_create(&dir, false)?;
    println!("{}", identity.fingerprint());
    Ok(())
}

fn load_verified_daemon_identity(state_dir: &Path) -> Result<HostIdentity> {
    let node_binding = load_host_binding(&state_dir.join("binding.json"))?;
    let pinned = node_binding
        .as_ref()
        .is_some_and(|b| b.state != HostBindingState::Pending);
    let identity = HostIdentity::load_or_create(state_dir, !pinned)?;
    if let Some(b) = &node_binding {
        if b.node_endpoint
            .as_ref()
            .is_some_and(|ep| ep != &identity.endpoint_id())
            || b.node_pqc
                .as_ref()
                .is_some_and(|pqc| pqc != &identity.pqc_digest())
        {
            return Err(Error::Io(std::io::Error::other(
                "durable host identity does not match pinned HostBinding",
            )));
        }
    }
    Ok(identity)
}

fn resolve_bin_dir(override_dir: Option<PathBuf>, state_dir: &Path, system_node: bool) -> PathBuf {
    override_dir.unwrap_or_else(|| {
        if system_node {
            PathBuf::from("/opt/kleya/bin")
        } else {
            std::env::current_exe()
                .ok()
                .and_then(|p| p.parent().map(Path::to_path_buf))
                .unwrap_or_else(|| state_dir.to_path_buf())
        }
    })
}

/// Refuse the runtime directory of a Node to any `kleyad` but its service.
///
/// A `kleya` from before `KLEYA_RUNTIME_DIR` was set on Nodes starts a `kleyad` there if the
/// service does not answer. That one would replace the sockets of the service, and cut the Node
/// off from its controller.
fn check_run_dir(run_dir: &Path, system_node: bool) -> Result<()> {
    if is_system_runtime_dir(run_dir) && !system_node {
        return Err(Error::ConfigInvalid {
            reason: format!(
                "{} belongs to the kleyad that runs as a service with --system-node",
                run_dir.display()
            ),
        });
    }
    Ok(())
}

/// The way to restart units: the supervisor of a host without systemd, or systemd.
fn unit_controller(supervisor: Option<PathBuf>, system_node: bool) -> Arc<dyn UnitController> {
    match supervisor {
        Some(socket) => Arc::new(SupervisedUnitController { socket }),
        None => Arc::new(SystemdUnitController {
            user_scope: !system_node,
        }),
    }
}

/// Serve, and meanwhile start the daemons of the Spaces that have a local store on this Node.
async fn serve_with_kept_spaces(
    serving: impl Future<Output = Result<()>>,
    supervisor: Option<Arc<CapabilitySupervisor>>,
) -> Result<()> {
    let starting = supervisor.map(|supervisor| {
        tokio::spawn(async move { supervisor.start_spaces_with_a_store().await })
    });
    let result = serving.await;
    if let Some(starting) = starting {
        starting.abort();
    }
    result
}

/// Run the `kleyad` server loop until `cancel` is triggered (or workstation idle timeout elapses).
pub async fn run_daemon(opts: ServeOptions, cancel: CancellationToken) -> Result<()> {
    let state_dir = resolve_state_dir(opts.state_dir.as_deref(), opts.system_node)?;
    let run_dir = resolve_runtime_dir(opts.run_dir.as_deref(), opts.system_node)?;
    check_run_dir(&run_dir, opts.system_node)?;
    let bin_dir = resolve_bin_dir(opts.bin_dir, &state_dir, opts.system_node);

    let seat = Seat::current().ok().map(Arc::new);
    if let Some(s) = &seat {
        s.watch()?;
    }
    let lock_guard = storage::lock(&state_dir)?;
    if let Some(s) = &seat {
        s.sweep();
    }
    push::sweep(&bin_dir);

    let identity = Arc::new(load_verified_daemon_identity(&state_dir)?);
    // Without every record, this kleyad could not tell which endpoints to refuse.
    let revoked = records::revoked_nodes(&state_dir)?;
    let endpoint = bind_endpoint(
        identity.transport.clone(),
        vec![AlpnName::core_v1().as_bytes().to_vec()],
        opts.loopback_only,
    )
    .await?;

    let router = Arc::new(BusRouter::new(
        endpoint.clone(),
        Arc::clone(&identity),
        LOCAL_REVISION.to_owned(),
    ));
    router.refuse_nodes(revoked);
    let units = unit_controller(opts.supervisor, opts.system_node);
    let supervisor = CapabilitySupervisor::new(bin_dir.clone(), units);
    let supervisor = Arc::new(supervisor.with_spaces_dir(spaces_state_dir(opts.system_node)?));
    let updater = seat.map(|s| Arc::new(CoreUpdater::new(s, cancel.clone())));
    let mut handler = DaemonCoreHandler::new(state_dir.clone());
    handler.bin_dir = Some(bin_dir);
    handler.supervisor = Some(Arc::clone(&supervisor));
    handler.updater.clone_from(&updater);
    let core_handler = Arc::new(handler);

    let has_node_binding = state_dir.join("binding.json").try_exists().unwrap_or(false);
    let node_task = has_node_binding.then(|| {
        spawn_node_outbound_loop(
            state_dir.join("binding.json"),
            Arc::clone(&router),
            Arc::clone(&core_handler),
            cancel.clone(),
        )
    });
    let idle_timeout = opts
        .idle_timeout_override
        .or_else(|| (!opts.system_node && !has_node_binding).then_some(WORKSTATION_IDLE_TIMEOUT));
    let idle_task = idle_timeout.map(|timeout| {
        spawn_workstation_idle_watcher(
            timeout,
            Arc::clone(&router),
            Arc::clone(&core_handler),
            cancel.clone(),
        )
    });

    let server = BusServer::bind(&run_dir, Arc::clone(&router), Some(core_handler))?;
    tracing::info!(
        endpoint_id = %identity.endpoint_id(),
        control_socket = %server.control_socket_path().display(),
        streams_socket = %server.streams_socket_path().display(),
        revision = LOCAL_REVISION,
        "kleyad listening"
    );

    let result = {
        let serving = server.run(cancel.clone());
        // On a workstation `kleya` starts the daemon of a Space.
        serve_with_kept_spaces(serving, opts.system_node.then_some(supervisor)).await
    };
    cancel.cancel();
    if let Some(t) = node_task {
        let _ = t.await;
    }
    if let Some(t) = idle_task {
        let _ = t.await;
    }
    close_endpoint(&endpoint).await;
    drop(lock_guard);

    match updater {
        Some(u) if u.update_ready() && !opts.restart_args.is_empty() => {
            Err(u.seat().restart(&opts.restart_args))
        }
        _ => result,
    }
}

fn spawn_node_outbound_loop(
    binding_path: PathBuf,
    router: Arc<BusRouter>,
    handler: Arc<DaemonCoreHandler>,
    cancel: CancellationToken,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut backoff = NODE_RECONNECT_BASE;
        loop {
            if cancel.is_cancelled() || handler.update_ready() {
                return;
            }
            let Ok(Some(mut binding)) = load_host_binding(&binding_path) else {
                return;
            };
            if binding.state == HostBindingState::Revoked
                || binding.controller == router.identity().endpoint_id()
            {
                return;
            }
            let Ok(ctrl_ep) = parse_endpoint_id(&binding.controller) else {
                return;
            };
            let (relay_hint, addr_hints) =
                router.peer_addr_hints(&ctrl_ep).unwrap_or((None, vec![]));
            let Ok(addr) =
                build_endpoint_addr(&binding.controller, relay_hint.as_deref(), &addr_hints)
            else {
                return;
            };

            let core_alpn = AlpnName::core_v1();
            let dialed = tokio::select! {
                () = cancel.cancelled() => return,
                res = dial_alpn(router.endpoint(), addr, &core_alpn) => res,
            };
            if let Ok(conn) = dialed {
                backoff = NODE_RECONNECT_BASE;
                let ended = tokio::select! {
                    () = cancel.cancelled() => return,
                    res = handler.run_node_core_session(
                        &conn,
                        &router,
                        &mut binding,
                        &binding_path,
                        &handler.boot_id,
                    ) => res,
                };
                if let Err(error) = ended {
                    tracing::debug!(%error, "kleya/core/1 session with the controller ended");
                }
            }

            tokio::select! {
                () = cancel.cancelled() => return,
                () = tokio::time::sleep(backoff) => {}
            }
            backoff = (backoff * 2).min(NODE_RECONNECT_CAP);
        }
    })
}

fn spawn_workstation_idle_watcher(
    timeout: Duration,
    router: Arc<BusRouter>,
    handler: Arc<DaemonCoreHandler>,
    cancel: CancellationToken,
) -> tokio::task::JoinHandle<()> {
    let check_every = IDLE_CHECK_INTERVAL
        .min(timeout / 2)
        .max(Duration::from_millis(25));
    tokio::spawn(async move {
        loop {
            tokio::select! {
                () = cancel.cancelled() => return,
                () = tokio::time::sleep(check_every) => {}
            }
            let idle = router.registered_capability_count() == 0
                && router.active_session_count() == 0
                && router.active_bus_client_count() == 0
                && handler.parked_session_count().await == 0
                && router.idle_elapsed() >= timeout;
            if idle {
                tracing::info!("kleyad exiting after workstation inactivity window");
                cancel.cancel();
                return;
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_service_of_a_node_uses_its_runtime_directory() {
        let system = Path::new("/run/kleya");
        assert!(check_run_dir(system, true).is_ok());
        assert!(check_run_dir(system, false).is_err());
        assert!(check_run_dir(Path::new("/tmp/run"), false).is_ok());
    }
}
