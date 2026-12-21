//! Top-level `kleyad serve` and `kleyad fingerprint` lifecycle wiring.

use crate::{
    core_session::DaemonCoreHandler,
    supervision::{CapabilitySupervisor, SystemdUnitController},
    update::Seat,
    LOCAL_REVISION,
};
use kleya_core::{AlpnName, Error, Result};
use kleya_ipc::resolve_runtime_dir;
use kleya_net::{
    identity::HostIdentity,
    router::{BusRouter, BusServer},
    storage,
    transport::{bind_endpoint, close_endpoint},
};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio_util::sync::CancellationToken;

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
pub fn print_fingerprint(state_dir: Option<&Path>, system_node: bool) -> Result<()> {
    let dir = resolve_state_dir(state_dir, system_node)?;
    let identity = HostIdentity::load_or_create(&dir, false)?;
    println!("{}", identity.fingerprint());
    Ok(())
}

/// Run the `kleyad` server loop until `cancel` is triggered.
pub async fn run_daemon(opts: ServeOptions, cancel: CancellationToken) -> Result<()> {
    let state_dir = resolve_state_dir(opts.state_dir.as_deref(), opts.system_node)?;
    let run_dir = resolve_runtime_dir(opts.run_dir.as_deref(), opts.system_node)?;
    let bin_dir = opts.bin_dir.unwrap_or_else(|| {
        if opts.system_node {
            PathBuf::from("/opt/kleya/bin")
        } else {
            std::env::current_exe()
                .ok()
                .and_then(|p| p.parent().map(Path::to_path_buf))
                .unwrap_or_else(|| state_dir.clone())
        }
    });

    let seat = Seat::current().ok().map(Arc::new);
    if let Some(s) = &seat {
        s.watch();
    }

    let _lock = storage::lock(&state_dir)?;
    if let Some(s) = &seat {
        s.sweep();
    }

    let identity = Arc::new(HostIdentity::load_or_create(&state_dir, true)?);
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
    let supervisor = Arc::new(CapabilitySupervisor::new(
        bin_dir,
        Arc::new(SystemdUnitController {
            user_scope: !opts.system_node,
        }),
    ));
    let core_handler = Arc::new(DaemonCoreHandler {
        state_dir,
        supervisor: Some(supervisor),
        opener: None,
        seat,
    });

    let server = BusServer::bind(&run_dir, Arc::clone(&router), Some(core_handler))?;
    tracing::info!(
        endpoint_id = %identity.endpoint_id(),
        control_socket = %server.control_socket_path().display(),
        streams_socket = %server.streams_socket_path().display(),
        revision = LOCAL_REVISION,
        "kleyad listening"
    );

    let result = server.run(cancel).await;
    close_endpoint(&endpoint).await;
    result
}
