//! Control of units through the socket of `kleyad supervise`, on a host without systemd.

use super::{capability_binary_name, UnitController, UNIT_COMMAND_LIMIT, UNIT_STATE_LIMIT};
use crate::{
    push::{failure, within},
    supervise::read_line,
};
use async_trait::async_trait;
use kleya_core::{limits::SUPERVISE_LINE_BYTES_MAX, CapabilityName, Result};
use kleya_ipc::supervise::{
    SuperviseAction, SuperviseReply, SuperviseRequest, SuperviseState, UnitName, SUPERVISE_LOG_DIR,
    SUPERVISE_VERSION,
};
use std::{io, path::PathBuf, time::Duration};
use tokio::{io::AsyncWriteExt as _, net::UnixStream};

/// The units of a host without systemd.
///
/// Every unit of the configuration starts with the host, so nothing is ever enabled or disabled.
#[derive(Debug, Clone)]
pub struct SupervisedUnitController {
    /// Socket of `kleyad supervise`.
    pub socket: PathBuf,
}

/// The name of a unit for people: `kleya-noded` or `kleya-spaced@work`.
fn shown(capability: &CapabilityName, instance: &str) -> String {
    let unit = capability_binary_name(capability);
    if instance == "default" {
        unit
    } else {
        format!("{unit}@{instance}")
    }
}

impl SupervisedUnitController {
    async fn ask(
        &self,
        action: SuperviseAction,
        capability: &CapabilityName,
        instance: &str,
        limit: Duration,
    ) -> Result<SuperviseState> {
        let request = SuperviseRequest {
            version: SUPERVISE_VERSION,
            action,
            unit: UnitName::new(capability_binary_name(capability))?,
            instance: (instance != "default").then(|| instance.to_owned()),
        };
        let mut line = serde_json::to_vec(&request).map_err(|e| failure(e.to_string()))?;
        line.push(b'\n');
        assert!(line.len() <= SUPERVISE_LINE_BYTES_MAX);
        let exchange = async {
            let mut stream = UnixStream::connect(&self.socket).await?;
            stream.write_all(&line).await?;
            let reply = read_line(&mut stream).await?;
            Ok::<SuperviseReply, io::Error>(serde_json::from_slice(&reply)?)
        };
        let unit = shown(capability, instance);
        let cannot = |why: String| {
            failure(format!(
                "kleyad supervise gives no answer about {unit}: {why}"
            ))
        };
        let reply = within(limit, exchange).await;
        let reply = reply.ok_or_else(|| cannot(format!("{} s have passed", limit.as_secs())))?;
        let reply = reply.map_err(|e| cannot(e.to_string()))?;
        if reply.version != SUPERVISE_VERSION {
            return Err(cannot(format!("it speaks version {}", reply.version)));
        }
        if reply.state == SuperviseState::UnknownUnit {
            return Err(failure(format!("there is no unit {unit} on that host")));
        }
        Ok(reply.state)
    }
}

#[async_trait]
impl UnitController for SupervisedUnitController {
    async fn restart(&self, capability: &CapabilityName, instance: &str) -> Result<()> {
        let action = SuperviseAction::Restart;
        let ended = self
            .ask(action, capability, instance, UNIT_COMMAND_LIMIT)
            .await;
        let unit = shown(capability, instance);
        match ended {
            Ok(SuperviseState::Running) => Ok(()),
            Ok(_) => Err(failure(format!(
                "cannot restart {unit}: its log on that host, {SUPERVISE_LOG_DIR}/{unit}.log, says why"
            ))),
            Err(error) => Err(failure(format!("cannot restart {unit}: {error}"))),
        }
    }

    async fn is_running(&self, capability: &CapabilityName, instance: &str) -> Result<bool> {
        let action = SuperviseAction::State;
        let state = self
            .ask(action, capability, instance, UNIT_STATE_LIMIT)
            .await?;
        Ok(state == SuperviseState::Running)
    }

    /// A unit of the configuration is always enabled, so this starts it if it does not run.
    async fn enable(&self, capability: &CapabilityName, instance: &str) -> Result<()> {
        if self.is_running(capability, instance).await? {
            return Ok(());
        }
        self.restart(capability, instance).await
    }

    async fn disable(&self, capability: &CapabilityName, instance: &str) -> Result<()> {
        let unit = shown(capability, instance);
        Err(failure(format!(
            "cannot stop {unit}: this Node has no systemd, and its services run until it ends"
        )))
    }
}
