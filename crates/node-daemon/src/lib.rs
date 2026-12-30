//! `kleya-noded` — remote compute execution Tier 1 capability daemon.
//!
//! Links zero `iroh` and zero cloud SDKs. Connects to local `kleyad.sock` and
//! `kleyad-streams.sock` (`ipc_version = 1`), registers ALPN `kleya/node/1`
//! with `paired-controller-only` policy, and serves `RemoteMachine`,
//! `RemoteJob`, pipe/PTY process execution, remote `TerminalAdapter`, and
//! streaming BLAKE3 file copy.

#![allow(clippy::module_name_repetitions)]

pub mod bus;
pub mod codec;
pub mod copy;
pub mod credentials;
pub mod groups;
pub mod library_credentials;
pub mod process;
pub mod programs;
pub mod readiness;
pub mod session;
pub mod storage;
pub mod task;
pub mod tasks;
pub mod terminal;

use kleya_core::{Error, Result};
use std::time::{SystemTime, UNIX_EPOCH};

/// Build revision advertised on `kleya/node/1` and `kleyad.sock`.
pub const LOCAL_REVISION: &str = env!("KLEYA_REVISION");

pub(crate) fn failure(msg: &str) -> Error {
    Error::Io(std::io::Error::other(msg))
}

pub(crate) fn invalid(msg: &str) -> Error {
    Error::ConfigInvalid { reason: msg.into() }
}

/// Unix time in seconds.
pub(crate) fn now_unix() -> Result<u64> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    Ok(now.map_err(|_| failure("the clock is not set"))?.as_secs())
}

pub(crate) fn protocol() -> Error {
    failure("invalid node protocol state")
}

pub(crate) fn channel_error<T>(_: T) -> Error {
    std::io::Error::new(
        std::io::ErrorKind::ConnectionAborted,
        "node stream channel interrupted",
    )
    .into()
}
